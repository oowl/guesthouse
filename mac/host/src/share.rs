// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Shared folder keys, path validation, and per-start Windows drive-mapping sticks.

use crate::driver_update::carrier::{self, RUN_FILE, SHARED_FOLDER};
use crate::install::windows::{STATUS_BYTES, STATUS_FILE};
use crate::store;
use guesthouse_share_core::{SHARE_ADDRESS, SHARE_KEY_FILE};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const KEY_BYTES: usize = 24;
const EXPLORER_WAIT_SECONDS: u32 = 90;

pub mod folders;

/// Returns whether `key` is safe to put in a WebDAV URL path (`1..=128` ASCII alphanumerics).
pub fn is_valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 128 && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Reads an existing valid `share.key` in `machine_folder`, if present.
pub fn existing_share_key(machine_folder: &Path) -> Option<String> {
    let key = fs::read_to_string(machine_folder.join(SHARE_KEY_FILE)).ok()?;
    let trimmed = key.trim();
    is_valid_key(trimmed).then(|| trimmed.to_owned())
}

/// Returns `machine_folder`'s persistent `share.key`, creating it (`0o600`) on first use.
pub fn share_key(machine_folder: &Path) -> io::Result<String> {
    let path = machine_folder.join(SHARE_KEY_FILE);
    if let Some(existing) = existing_share_key(machine_folder) {
        return Ok(existing);
    }
    let mut raw = [0u8; KEY_BYTES];
    File::open("/dev/urandom")?.read_exact(&mut raw)?;
    let key: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
        Ok(mut file) => {
            file.write_all(format!("{key}\n").as_bytes())?;
            Ok(key)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => existing_share_key(machine_folder)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid existing share.key")),
        Err(err) => Err(err),
    }
}

fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Returns a user-facing refusal message if `folder` cannot be safely shared with a guest.
pub fn share_problem(
    support_dir: Option<&Path>,
    machines: &[store::Machine],
    folder: &str,
) -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    share_problem_with_home(home.as_deref(), support_dir, machines, folder)
}

pub(crate) fn share_problem_with_home(
    home: Option<&Path>,
    support_dir: Option<&Path>,
    machines: &[store::Machine],
    folder: &str,
) -> Option<String> {
    let candidate = Path::new(folder);
    if folder.is_empty() || !candidate.is_dir() {
        return Some(format!("{folder} is missing. Choose another shared folder in the settings."));
    }
    let folder_real = real(candidate);
    if folder_real == Path::new("/") {
        return Some("Cannot share the Mac's root folder with a guest.".to_owned());
    }
    if let Some(home_real) = home.map(real) {
        if folder_real == home_real || home_real.starts_with(&folder_real) {
            return Some(
                "A guest can change anything inside its shared folder, so it cannot be your home folder or contain it."
                    .to_owned(),
            );
        }
        if let Ok(rel) = folder_real.strip_prefix(&home_real)
            && let Some(first) = rel.components().next()
        {
            let name = first.as_os_str().to_string_lossy();
            if name.starts_with('.') || name == "Library" {
                return Some("Cannot share a hidden folder or your Library folder with a guest.".to_owned());
            }
        }
    }
    if let Some(support_real) = support_dir.map(real)
        && (folder_real.starts_with(&support_real) || support_real.starts_with(&folder_real))
    {
        return Some(
            "The shared folder cannot overlap Guesthouse's own application support folder.".to_owned(),
        );
    }
    for machine in machines {
        let mut protected = vec![PathBuf::from(&machine.disk)];
        for extra in &machine.extra_disks {
            protected.push(PathBuf::from(&extra.path));
        }
        if let Some(launch) = &machine.launch {
            protected.push(launch.firmware_vars.clone());
            protected.push(launch.firmware_code.clone());
        }
        for file in protected {
            if !file.as_os_str().is_empty() && real(&file).starts_with(&folder_real) {
                return Some(format!(
                    "The shared folder holds {}, which {} starts from. Choose a folder that holds no machine's disk or firmware files.",
                    file.display(),
                    machine.name
                ));
            }
        }
    }
    None
}

/// Builds the PowerShell script run by `GuesthouseStart` to raise WebDAV's 50 MB default limit and
/// map `http://10.0.2.4/<key>/` as a network drive for the active Explorer user.
pub fn windows_share_script(key: &str, preferred: Option<char>) -> Result<String, String> {
    if preferred.is_some_and(|letter| !letter.is_ascii_uppercase()) {
        return Err("Choose a drive letter from A to Z.".into());
    }
    if !is_valid_key(key) {
        return Err("Invalid share key.".to_owned());
    }
    let address = guesthouse_share_core::share_address(key);
    let result = SHARED_FOLDER.result_line();
    Ok(r#"# @ADDRESS@ @LETTER@
param([string]$Drive)
$Result = '@RESULT@'
$Params = 'HKLM:\SYSTEM\CurrentControlSet\Services\WebClient\Parameters'
try {
  if ((Get-ItemProperty $Params -ErrorAction SilentlyContinue).FileSizeLimitInBytes -ne -1) {
    Set-ItemProperty $Params FileSizeLimitInBytes -1 -Type DWord
    Stop-Service WebClient -Force -ErrorAction SilentlyContinue
  }
  Start-Service WebClient -ErrorAction SilentlyContinue
} catch {}

$User = ''
for ($i = 0; $i -lt @WAIT@; $i++) {
  $User = (Get-Process explorer -IncludeUserName -ErrorAction SilentlyContinue | Select-Object -First 1).UserName
  if ($User) { break }
  Start-Sleep -Seconds 1
}
# Run in the Explorer session. Read only the data line from the current stick.
# A saved logon task must never execute a file on a different removable disk.
if ($Drive -cnotmatch '^[A-Z]$') { throw 'Invalid drive' }
$Map = @'
$ErrorActionPreference = 'Stop'
$File = '@DRIVE@:\guesthouse-shared-folder.ps1'
if (-not (Test-Path -LiteralPath $File)) { exit }
$Line = Get-Content -LiteralPath $File -TotalCount 1
if (-not ($Line -cmatch '^# (http://10\.0\.2\.4/([A-Za-z0-9]{1,128})/) ([A-Z]|-)$')) { exit }
$Address = $Matches[1]
$Key = $Matches[2]
$Prefer = $Matches[3]
# Select WebClient explicitly instead of trying an SMB share first.
$Remote = "\\10.0.2.4@80\DavWWWRoot\$Key"
function Find-Drive {
  $Drives = $Network.EnumNetworkDrives()
  # WshCollection exposes Count as a method. Length is its numeric property.
  for ($i = 0; $i -lt $Drives.Length; $i += 2) {
    $Path = $Drives.Item($i+1).TrimEnd('\')
    # EnumNetworkDrives can retain @80 but drop DavWWWRoot from a WebClient path.
    if ($Path -in @($Remote, "\\10.0.2.4@80\$Key", "\\10.0.2.4\$Key", "\\10.0.2.4\DavWWWRoot\$Key", $Address.TrimEnd('/'))) {
      $Local = $Drives.Item($i).ToUpperInvariant()
      if ($Local -cmatch '^[A-Z]:$') { return $Local }
    }
  }
}
function Sync-Drive {
  $Network = New-Object -ComObject WScript.Network
  $Local = Find-Drive
  if (-not $Local) {
    $Used = [IO.DriveInfo]::GetDrives().Name
    foreach ($Letter in (@($Prefer) + [char[]](90..68))) {
      if ($Letter -eq '-' -or $Used -contains ("$Letter" + ':\')) { continue }
      try {
        $Local = "$Letter" + ':'
        $Network.MapNetworkDrive($Local, $Remote, $false)
        break
      } catch {
        # Only a letter collision can be resolved by trying another letter.
        $Code = $_.Exception.GetBaseException().HResult -band 65535
        if ($Code -ne 85) { return '!' + $Code }
        $Local = $null
      }
    }
  }
  if (-not $Local) { return 'E:L' }
  if (-not [IO.Directory]::Exists("$Local\")) { return 'E:R' }
  return '1:' + $Local[0]
}
function Send-Report([string]$Report) {
  # Keep the fixed-size body. A Windows error is ! followed by a big-endian WORD.
  if ($Report.StartsWith('!')) {
    $Code = [uint16]$Report.Substring(1)
    $Bytes = [byte[]]@(33, ($Code -shr 8), ($Code -band 255))
  } else { $Bytes = [Text.Encoding]::ASCII.GetBytes($Report) }
  $Request = [Net.HttpWebRequest]::Create($Address)
  $Request.Proxy = $null
  $Request.AllowAutoRedirect = $false
  $Request.Timeout = 2000
  $Request.ReadWriteTimeout = 2000
  $Request.KeepAlive = $false
  $Request.Method = 'GHDRIVE'
  $Request.ContentLength = $Bytes.Length
  $Stream = $Request.GetRequestStream()
  try { $Stream.Write($Bytes, 0, $Bytes.Length) } finally { $Stream.Dispose() }
  $Response = $Request.GetResponse()
  try { if ([int]$Response.StatusCode -ne 204) { throw 'Report rejected' } }
  finally { $Response.Close() }
}
do {
  try { $Report = Sync-Drive } catch { $Report = 'E:M' }
  $Sent = $false
  foreach ($Delay in 0,1,2,4) {
    if ($Delay) {
      Start-Sleep -Seconds $Delay
      if ((Get-Content -LiteralPath $File -TotalCount 1 -ErrorAction SilentlyContinue) -cne $Line) { exit }
    }
    try { Send-Report $Report; $Sent = $true; break }
    catch { Write-Warning "Drive report failed ($($_.Exception.HResult))" }
  }
  if ($Sent -and $Report.StartsWith('1:')) { Start-Sleep -Seconds 60 }
  else { Start-Sleep -Seconds 10 }
} while ((Get-Content -LiteralPath $File -TotalCount 1 -ErrorAction SilentlyContinue) -ceq $Line)
'@
$Encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($Map.Replace('@DRIVE@',$Drive)))
$Shell = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
$Action = New-ScheduledTaskAction -Execute $Shell -Argument "-NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand $Encoded"
if ($User) {
  $Principal = New-ScheduledTaskPrincipal -UserId $User -LogonType Interactive -RunLevel Limited
  $Trigger = New-ScheduledTaskTrigger -AtLogOn -User $User
} else {
  # First boot may sit at the login screen for hours. Use the local Users group.
  $Principal = New-ScheduledTaskPrincipal -GroupId 'S-1-5-32-545' -RunLevel Limited
  $Trigger = New-ScheduledTaskTrigger -AtLogOn
}
$Settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew
try {
  Register-ScheduledTask -TaskName gpupv-share -Action $Action -Trigger $Trigger -Settings $Settings -Principal $Principal -Force -ErrorAction Stop | Out-Null
  if ($User -or (Get-Process explorer -ErrorAction SilentlyContinue)) {
    Start-ScheduledTask -TaskName gpupv-share -ErrorAction Stop
  }
  "$Result ok"
} catch { "$Result failed 0xmap" }
"#
    .replace("@ADDRESS@", &address)
    .replace("@LETTER@", &preferred.unwrap_or('-').to_string())
    .replace("@RESULT@", &result)
    .replace("@WAIT@", &EXPLORER_WAIT_SECONDS.to_string()))
}

/// Builds a fresh `share-stick.img` inside `run_dir` so `GuesthouseStart` maps the Windows share
/// once for this boot. Never reuse across boots (`GHSTAT.TXT` must start empty).
pub fn prepare_windows_share_stick(
    run_dir: &Path,
    key: &str,
    preferred: Option<char>,
    now_seconds: u64,
) -> Result<PathBuf, String> {
    let script = windows_share_script(key, preferred)?;
    let run_txt = carrier::text(&carrier::request_id(now_seconds, "share"), &[SHARED_FOLDER])?;
    fs::create_dir_all(run_dir).map_err(|e| format!("Cannot make run folder: {e}"))?;
    let staging = run_dir.join("share-stick-files");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| format!("Cannot stage share stick: {e}"))?;

    let status_path = staging.join(STATUS_FILE);
    let run_path = staging.join(RUN_FILE);
    let script_path = staging.join(SHARED_FOLDER.file);
    let write_res = fs::write(&status_path, vec![0u8; STATUS_BYTES])
        .and_then(|()| fs::write(&run_path, run_txt.as_bytes()))
        .and_then(|()| fs::write(&script_path, script.as_bytes()))
        .map_err(|e| format!("Cannot write share stick files: {e}"));
    if let Err(err) = write_res {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    let image = run_dir.join("share-stick.img");
    let files = [status_path, run_path, script_path];
    let made = crate::install::stick::make(&image, &files);
    let _ = fs::remove_dir_all(&staging);
    made.map(|()| image)
}

pub use guesthouse_share_core::drive::Report as DriveReport;

pub fn drive_report(machines: &Path, id: &str) -> Option<DriveReport> {
    guesthouse_share_core::drive::last_report(&store::run_folder(machines, id))
}

/// Only a fresh, per-run report is a connected drive. A preference is not a report.
pub fn connected_drive(machines: &Path, id: &str) -> Option<char> {
    guesthouse_share_core::drive::current(&store::run_folder(machines, id))
}

pub fn set_quarantine(machines: &Path, id: &str, enabled: bool) -> Result<(), String> {
    let machine = store::find(machines, id)?;
    crate::snapshots::refuse_unless_stopped(machines, &machine)?;
    store::update_settings_json(machines, id, |settings| {
        if settings["kind"] != crate::launch::WINDOWS && settings["kind"] != crate::launch::LINUX {
            return Err("Quarantine requires a Windows or Linux shared folder.".into());
        }
        settings["share_quarantine"] = enabled.into();
        Ok(())
    })
}

pub fn set_drive(machines: &Path, id: &str, letter: Option<char>) -> Result<(), String> {
    if letter.is_some_and(|letter| !letter.is_ascii_uppercase()) {
        return Err("Choose a drive letter from A to Z.".into());
    }
    store::update_settings_json(machines, id, |settings| {
        if settings["kind"] != crate::launch::WINDOWS {
            return Err("Drive letters require a Windows machine.".into());
        }
        settings["share_drive"] = letter.map(|ch| ch.to_string()).into();
        Ok(())
    })
}

/// Returns the WebDAV URL base (`10.0.2.4`) re-exported for convenience.
pub const fn webdav_host() -> &'static str {
    SHARE_ADDRESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_state_core::common::State;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("gh-mac-share-{name}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn share_key_is_created_once_and_kept_across_calls() {
        let dir = Scratch::new("key");
        let first = share_key(&dir.0).unwrap();
        assert!(is_valid_key(&first));
        assert!(first.len() >= 32);
        let second = share_key(&dir.0).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn share_problem_refuses_home_hidden_library_support_and_machine_files() {
        let dir = Scratch::new("rules");
        let home = dir.0.join("user");
        let docs = home.join("Documents/Shared");
        let hidden = home.join(".ssh");
        let library = home.join("Library/Caches");
        let support = dir.0.join("Support");
        let outside = dir.0.join("Games");
        let machine_dir = support.join("Machines/win");
        for p in [&docs, &hidden, &library, &outside, &machine_dir] {
            fs::create_dir_all(p).unwrap();
        }
        let ext_disk = outside.join("win.img");
        fs::write(&ext_disk, "").unwrap();
        let machines = vec![store::Machine {
            id: "win".into(),
            name: "Windows 11".into(),
            kind: "windows".into(),
            cores: 4,
            memory_mb: 8192,
            disk: ext_disk.display().to_string(),
            disk_flush: Default::default(),
            frames: None,
            qmp: None,
            clipboard: None,
            guest_agent: None,
            state: State::Off,
            folder: machine_dir.display().to_string(),
            startable: false,
            modes: vec![],
            remote_view: false,
            clipboard_shared: false,
            sound: true,
            start_with_pc: false,
            memory_give_back: false,
            host_swap_mb: None,
            tso: false,
            tso_choice: None,
            system_disk_virtio: false,
            pause_on_sleep: false,
            on_close: Default::default(),
            remote_port: None,
            shared_folder: None,
            shared_folder_read_only: false,
            shared_folder_virtiofs: false,
            shared_folder_virtiofs_cache_ms: 0,
            shared_folder_virtiofs_cache_ms_explicit: false,
            shared_folder_project_files: false,
            virtiofs_folder: None,
            share_address: None,
            share_drive: None,
            mac_folders: Default::default(),
            share_quarantine: false,
            throwaway: false,
            delete_when_stopped: false,
            auto_snapshot: false,
            disk_folder: None,
            extra_disks: vec![],
            network: Default::default(),
            remote_desktop: None,
            ssh: None,
            tpm: false,
            secure_boot: false,
            allow_mcp: false,
            vmm: Default::default(),
            require_confinement: false,
            launch: None,
        }];

        let check = |p: &Path| {
            share_problem_with_home(Some(&home), Some(&support), &machines, &p.display().to_string())
        };
        assert!(check(&dir.0.join("missing")).is_some());
        assert!(check(Path::new("/")).is_some());
        assert!(check(&home).is_some());
        assert!(check(&dir.0).is_some(), "contains home");
        assert!(check(&hidden).is_some());
        assert!(check(&library).is_some());
        assert!(check(&support).is_some());
        assert!(check(&outside).is_some(), "contains win.img");
        assert_eq!(check(&docs), None);
    }

    #[test]
    fn explorer_drive_pairs_use_the_numeric_wsh_collection_length() {
        let script = windows_share_script("abc123", Some('S')).unwrap();
        let find = script
            .split_once("function Find-Drive {")
            .unwrap()
            .1
            .split_once("function Sync-Drive")
            .unwrap()
            .0;
        assert!(find.contains("$Drives = $Network.EnumNetworkDrives()"));
        assert!(find.contains("$i -lt $Drives.Length; $i += 2"));
        assert!(find.contains("$Drives.Item($i+1)") && find.contains("$Drives.Item($i)"));
        assert!(!find.contains("$Drives.Count"));
    }

    #[test]
    fn explorer_recognizes_the_webclient_path_on_the_next_refresh() {
        let script = windows_share_script("abc123", Some('S')).unwrap();
        let find = script.split_once("function Sync-Drive").unwrap().0;
        assert!(find.contains(r#"$Path -in @($Remote, "\\10.0.2.4@80\$Key","#));
        assert!(find.contains("return $Local"));
    }

    #[test]
    fn mapping_uses_webclient_and_preserves_the_underlying_error() {
        let script = windows_share_script("abc123", Some('S')).unwrap();
        assert!(script.contains(r#"$Remote = "\\10.0.2.4@80\DavWWWRoot\$Key""#));
        assert!(script.contains("GetBaseException().HResult -band 65535"));
        assert!(script.contains("if ($Code -ne 85) { return '!' + $Code }"));
        assert!(script.contains("[byte[]]@(33, ($Code -shr 8), ($Code -band 255))"));
    }

    #[test]
    fn report_retries_without_remapping_and_stops_on_a_changed_stick() {
        let script = windows_share_script("abc123", None).unwrap();
        let retries = script.split_once("foreach ($Delay in 0,1,2,4)").unwrap().1;
        assert!(!retries.contains("Sync-Drive"));
        assert!(retries.find("-cne $Line").unwrap() < retries.find("Send-Report $Report").unwrap());
        assert!(retries.contains("$Sent = $true; break"));
        assert!(retries.contains("else { Start-Sleep -Seconds 10 }"));
        for code in ["E:L", "E:M", "E:R"] {
            assert!(script.contains(code));
        }
    }

    #[test]
    fn windows_share_script_embeds_key_and_webdav_address() {
        let script = windows_share_script("abc123", Some('S')).unwrap();
        assert!(script.starts_with("# http://10.0.2.4/abc123/ S\n"));
        assert!(script.contains("EnumNetworkDrives") && script.contains("GHDRIVE"));
        assert!(script.contains("-AtLogOn") && script.contains("Start-Sleep -Seconds 60"));
        assert!(script.contains("-GroupId 'S-1-5-32-545' -RunLevel Limited"));
        assert!(!script.contains("0xnouser"));
        let task = script.split_once("$Map = @'").unwrap().1;
        assert!(!task.contains("abc123"), "task arguments must not hold the share key");
        assert!(!script.contains("RemoveNetworkDrive"));
        assert!(windows_share_script("abc123", Some('s')).is_err());
        assert!(windows_share_script("abc123", None).unwrap().starts_with("# http://10.0.2.4/abc123/ -\n"));
        assert!(script.contains("http://10.0.2.4/abc123/"));
        assert!(script.contains("FileSizeLimitInBytes"));
        assert!(script.contains("guesthouse: shared-folder"));
        assert!(script.contains("\"$Result ok\""));
        assert!(windows_share_script("", None).is_err());
        assert!(windows_share_script("bad/key", None).is_err());
    }
}
