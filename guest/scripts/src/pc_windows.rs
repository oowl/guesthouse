//! What the guest's scripts do in a Windows that starts from a drive of the PC, and so also starts the
//! PC itself: what they are told, what they then leave alone, and the question about hibernation that
//! goes first (`linux/app-core/data/hibernation.ps1`). Functions stand in for the registry, the services
//! and the folders' rules, and folders for the driver's store and Windows' own.

use crate::{Said, Scratch, functions_from, guest_script, names, quote, run, shell};
use std::fs;
use std::path::{Path, PathBuf};

const OFFERED: &str = "32.0.16.1800";
const STORE_FOLDER: &str = "nv_dispi.inf_amd64_gpupv";
const ALSO_STARTS_PC: &str = "$alsoStartsPc = $true";

fn hibernation_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../linux/app-core/data/hibernation.ps1")
}

/// Runs the script on a registry with these values, none where there is none, and a drive's top folder.
fn hibernation(shell: &str, enabled: Option<&str>, fast: Option<&str>, drive: &Path) -> Said {
    let value = |name: &str, value: Option<&str>| {
        value.map(|value| format!("$registry['{name}'] = {value}\n")).unwrap_or_default()
    };
    run(
        shell,
        &format!(
            "$registry = @{{}}\n{}{}\
             function Get-ItemProperty {{\n\
                 [CmdletBinding()] param([string]$LiteralPath, [string]$Name)\n\
                 $places = @{{ HibernateEnabled = 'CONTROL\\Power'; HiberbootEnabled = 'CONTROL\\Session Manager\\Power' }}\n\
                 if ($LiteralPath -ne $places[$Name]) {{ throw \"read $LiteralPath for $Name\" }}\n\
                 if (-not $registry.ContainsKey($Name)) {{ throw 'no such value' }}\n\
                 [pscustomobject]@{{ $Name = $registry[$Name] }}\n\
             }}\n\
             & {} -Control 'CONTROL' -Drive {}",
            value("HibernateEnabled", enabled),
            value("HiberbootEnabled", fast),
            quote(&hibernation_script()),
            quote(drive)
        ),
    )
}

#[test]
fn hibernation_is_off_only_when_windows_clearly_says_so() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let drive = scratch.path("C");
    fs::create_dir_all(&drive).unwrap();
    for (enabled, fast, said) in [
        (Some("0"), Some("0"), ["hibernation off", "fast startup off"]),
        // powercfg /hibernate off leaves Fast Startup's own switch on, which does nothing by itself.
        (Some("0"), Some("1"), ["hibernation off", "fast startup off"]),
        (Some("0"), None, ["hibernation off", "fast startup off"]),
        (Some("1"), Some("1"), ["hibernation on", "fast startup on"]),
        (Some("1"), Some("0"), ["hibernation on", "fast startup off"]),
        (Some("1"), None, ["hibernation on", "fast startup unknown"]),
        (None, Some("1"), ["hibernation unknown", "fast startup on"]),
        (None, None, ["hibernation unknown", "fast startup unknown"]),
        (Some("'0'"), Some("0"), ["hibernation unknown", "fast startup off"]),
    ] {
        let found = hibernation(shell, enabled, fast, &drive);
        assert_eq!(found.lines(), said, "{enabled:?} {fast:?}{found}");
    }
}

#[test]
fn a_hibernation_file_that_is_still_there_counts_as_on_and_a_drive_that_cannot_be_read_as_unknown() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let drive = scratch.path("C");
    fs::create_dir_all(&drive).unwrap();
    fs::write(drive.join("hiberfil.sys"), "a session").unwrap();
    let there = hibernation(shell, Some("0"), Some("0"), &drive);
    assert_eq!(there.lines()[0], "hibernation on", "{there}");
    let unread = hibernation(shell, Some("0"), Some("0"), &scratch.path("nowhere"));
    assert_eq!(unread.lines()[0], "hibernation unknown", "{unread}");
}

/// A disc with the offered driver on it, and where the store goes, which such a Windows never had.
struct Store {
    root: PathBuf,
    disc: PathBuf,
    _scratch: Scratch,
}

impl Store {
    fn new() -> Self {
        let scratch = Scratch::new();
        let (root, disc) = (scratch.path("HostDriverStore").join("FileRepository"), scratch.path("nvidia"));
        write_driver(&disc, OFFERED, "newer");
        Self { root, disc, _scratch: scratch }
    }

    fn folder(&self) -> PathBuf {
        self.root.join(STORE_FOLDER)
    }
}

fn write_driver(folder: &Path, version: &str, contents: &str) {
    fs::create_dir_all(folder).unwrap();
    fs::write(folder.join("nv_dispi.inf"), format!("[Version]\r\nDriverVer=01/01/2026,{version}\r\n"))
        .unwrap();
    fs::write(folder.join("nvwgf2umx.dll"), contents).unwrap();
}

#[test]
fn the_first_copy_goes_where_no_store_was_and_is_all_that_is_made() {
    let Some(shell) = shell() else { return };
    let store = Store::new();
    let update = || {
        run(
            shell,
            &format!(
                "& {} -Version {OFFERED} -Source {} -StoreRoot {} -NoQueue",
                quote(&guest_script("nv-store.ps1")),
                quote(&store.disc),
                quote(&store.root)
            ),
        )
    };
    let said = update();
    assert_eq!(said.lines(), ["store copying".to_owned(), format!("store replaced {OFFERED}")], "{said}");
    assert_eq!(names(&store.folder()), names(&store.disc));
    assert_eq!(names(&store.root).len(), names(&store.disc).len(), "nothing beside it");
    let again = update();
    assert_eq!(again.lines(), [format!("store current {OFFERED}")], "{again}");
}

/// The rename that Windows refuses while a program has a file there open. Any other guest has the change
/// queued for its next boot, which for this Windows may be the PC's own.
#[test]
fn a_refused_rename_queues_nothing_and_leaves_the_driver_that_is_there() {
    let Some(shell) = shell() else { return };
    for (no_queue, said) in
        [("-NoQueue", "store failed: a program has the driver there open"), ("", "QUEUED")]
    {
        let store = Store::new();
        write_driver(&store.folder(), "32.0.15.9159", "old");
        let done = run(
            shell,
            &format!(
                ". {} -StoreRoot {root}\n\
                 function Move-Folder($from, $to) {{ throw 'in use' }}\n\
                 function Add-Pending($store, $new, $old) {{ 'QUEUED' }}\n\
                 Update-Store -Version {OFFERED} -Source {} -StoreRoot {root} -StoreFolder {STORE_FOLDER} {no_queue}",
                quote(&guest_script("nv-store.ps1")),
                quote(&store.disc),
                root = quote(&store.root),
            ),
        );
        assert!(done.lines().iter().any(|line| line.starts_with(said)), "{no_queue}{done}");
        assert_eq!(done.lines().contains(&"QUEUED"), no_queue.is_empty(), "{done}");
        assert_eq!(fs::read_to_string(store.folder().join("nvwgf2umx.dll")).unwrap(), "old");
    }
}

/// Files have no version here, so the size tells them apart.
#[test]
fn a_comparison_names_what_is_missing_or_another_and_changes_nothing() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let (root, windows) = (scratch.path("FileRepository"), scratch.path("Windows"));
    for folder in [&root.join(STORE_FOLDER), &windows.join("System32"), &windows.join("SysWOW64")] {
        fs::create_dir_all(folder).unwrap();
    }
    let mut list = String::new();
    for (folder, name, there) in [
        ("System32", "same.dll", Some("the driver's")),
        ("System32", "other.dll", Some("another driver's own")),
        ("SysWOW64", "missing.dll", None),
        ("System32", "renamed.dll", Some("the driver's")),
    ] {
        fs::write(root.join(STORE_FOLDER).join(format!("src-{name}")), "the driver's").unwrap();
        if let Some(there) = there {
            fs::write(windows.join(folder).join(name), there).unwrap();
        }
        list.push_str(&format!("{folder}\tsrc-{name}\t{name}\r\n"));
    }
    let list_file = scratch.path("nv-files.txt");
    fs::write(&list_file, list).unwrap();
    let before = names(&windows);
    let said = run(
        shell,
        &format!(
            "$env:windir = {}; & {} {} -StoreRoot {} -Compare -Driver '{OFFERED}'",
            quote(&windows),
            quote(&guest_script("nv-files.ps1")),
            quote(&list_file),
            quote(&root)
        ),
    );
    assert_eq!(
        said.lines(),
        [r"other System32\other.dll", r"missing SysWOW64\missing.dll", "differs 2"],
        "{said}"
    );
    assert_eq!(names(&windows), before);
    assert_eq!(
        fs::read_to_string(windows.join("System32").join("other.dll")).unwrap(),
        "another driver's own",
        "it was only looked at"
    );
}

#[test]
fn a_file_of_the_drivers_own_version_must_be_that_one_and_a_loader_may_be_newer() {
    let Some(shell) = shell() else { return };
    let said = run(
        shell,
        &format!(
            "{}
             function Build($version, $length) {{ [pscustomobject]@{{ Version = [version]$version; Length = $length }} }}
             function Look($name, $own, $there) {{ \"$name $(Get-Difference $own $there ([version]'{OFFERED}'))\".Trim() }}
             Look 'the same' (Build '{OFFERED}' 9) (Build '{OFFERED}' 9)
             Look 'older' (Build '{OFFERED}' 9) (Build '32.0.15.9159' 9)
             Look 'newer' (Build '{OFFERED}' 9) (Build '32.0.17.1000' 9)
             Look 'another build' (Build '{OFFERED}' 9) (Build '{OFFERED}' 10)
             Look 'an older loader' (Build '1.4.300.0' 9) (Build '1.3.200.0' 9)
             Look 'a newer loader' (Build '1.4.300.0' 9) (Build '1.4.350.0' 7)
             Look 'nothing to compare with' $null (Build '1.0.0.0' 9)
             Look 'gone' (Build '{OFFERED}' 9) $null",
            functions_from(&guest_script("nv-files.ps1"), &["Get-Difference"])
        ),
    );
    assert_eq!(
        said.lines(),
        [
            "the same",
            "older other",
            "newer other",
            "another build other",
            "an older loader other",
            "a newer loader",
            "nothing to compare with",
            "gone missing"
        ],
        "{said}"
    );
}

/// PowerShell that runs what `script` does once its functions are there, so that others can stand in for
/// them, and without the statement that loads the guest's own `session.ps1`.
fn steps_of(script: &str) -> String {
    format!(
        "$script = [System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$null, [ref]$null)
        $steps = foreach ($step in $script.EndBlock.Statements) {{
            if ($step -is [System.Management.Automation.Language.FunctionDefinitionAst]) {{ continue }}
            if ($step.Extent.Text -match '^\\. .*session\\.ps1') {{ continue }}
            $step.Extent.Text
        }}
        . ([scriptblock]::Create($steps -join \"`n\"))",
        quote(&guest_script(script))
    )
}

#[test]
fn only_guesthouses_own_folders_are_looked_after() {
    let Some(shell) = shell() else { return };
    let look = |first: &str| {
        let scratch = Scratch::new();
        let said = run(
            shell,
            &format!(
                "$env:ProgramFiles = {}; $env:ProgramData = {}; $env:windir = {}\n\
                 function Protect-Folder($Folder) {{ \"rules of $(Split-Path -Leaf (Split-Path $Folder)) $(Split-Path -Leaf $Folder)\" }}\n\
                 function Test-Path {{ $true }}\n\
                 function Get-ItemProperty {{ [pscustomobject]@{{ SystemSetupInProgress = 0; OOBEInProgress = 0 }} }}\n\
                 function Remove-Item {{ }}\n\
                 function Move-LeftPassword {{ 'moved' }}\n\
                 {first}\n{}",
                quote(&scratch.path("Program Files")),
                quote(&scratch.path("ProgramData")),
                quote(&scratch.path("Windows")),
                steps_of("guest-rights.ps1")
            ),
        );
        assert!(scratch.path("ProgramData").join("Guesthouse").join("cap").is_dir(), "{said}");
        said
    };
    let own = look(ALSO_STARTS_PC);
    let rules: Vec<&str> =
        own.lines().into_iter().filter(|line| !line.ends_with("SYSTEM and administrators only")).collect();
    assert_eq!(rules, ["rules of Program Files Guesthouse", "rules of ProgramData Guesthouse"], "{own}");
    // Any other guest has all of it done.
    let all = look("");
    for step in ["gpupv", "took away the answer file", "sign-in password: moved"] {
        assert!(all.lines().iter().any(|line| line.contains(step)), "{step}{all}");
    }
}

#[test]
fn the_shared_folder_comes_without_a_change_to_the_file_size_limit() {
    let Some(shell) = shell() else { return };
    let share = |first: &str| {
        run(
            shell,
            &format!(
                "function Get-ItemProperty {{ [pscustomobject]@{{ FileSizeLimitInBytes = 50000000 }} }}\n\
                 function Set-ItemProperty {{ 'LIMIT CHANGED' }}\n\
                 function Stop-Service {{ 'STOPPED' }}\n\
                 function Start-Service {{ 'started' }}\n\
                 function Invoke-SessionCommand {{ [pscustomobject]@{{ Nobody = $false; Ran = $true; Code = 0 }} }}\n\
                 {first}\n{}",
                steps_of("share-start.ps1")
            ),
        )
    };
    let own = share(ALSO_STARTS_PC);
    assert_eq!(own.lines(), ["started", "mapped"], "{own}");
    let other = share("");
    assert_eq!(other.lines(), ["LIMIT CHANGED", "STOPPED", "started", "mapped"], "{other}");
}
