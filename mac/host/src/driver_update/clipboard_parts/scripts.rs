// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The two clipboard entries' scripts, which the start-time task runs from the stick as it runs the
//! graphics driver's (`-Drive` is the stick's letter, found by its label, never assumed). Each says
//! exactly one line beginning with its own result line, in the words `clipboard_parts::parse`
//! reads. Only migration from the old class-wide port policy calls for a restart.

use super::{HELPER_WITH_OSMOSE, HELPER_WITHOUT_OSMOSE, LATER, OK, OLD_POLICY, PORT_CLOSED, READY, SIGN_IN};
use crate::driver_update::carrier::{CLIPBOARD_HELPER, VIRTIO_SERIAL};
use crate::install::virtio_win;
use crate::install::windows::CLIPBOARD_INSTALL_FILE;

/// virtio's serial device as Windows names it: modern (`0x1043`) and transitional (`0x1003`).
const SERIAL_DEVICES: [&str; 2] = ["VEN_1AF4&DEV_1043", "VEN_1AF4&DEV_1003"];

/// Windows' error for a device that takes its new driver at the next start (`CM_PROB_NEED_RESTART`),
/// and `pnputil`'s exit code that says the same (`ERROR_SUCCESS_REBOOT_REQUIRED`).
const NEEDS_RESTART_PROBLEM: u32 = 14;
const RESTART_PENDING_EXIT: u32 = 3010;

/// Where the helper's install script puts the program and how it names it in the Run key; the
/// tests hold these to the install script's own text.
pub(super) const HELPER_PROGRAM: &str = r"Guesthouse\guesthouse-clipboard.exe";
pub(super) const RUN_KEY: &str = r"HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
pub(super) const RUN_NAME: &str = "GuesthouseClipboard";

/// The install script's exit code for a helper that is in but whose port a person's ordinary
/// rights cannot open, which would leave the clipboard doing nothing.
pub(super) const PORT_CLOSED_EXIT: u32 = 2;

/// Its exit code for a helper that is in, when the old class-wide port policy could not be looked at
/// or undone. That says nothing about the helper's own port.
pub(super) const OLD_POLICY_EXIT: u32 = 4;

const FAILED: &str = "failed";

/// The serial driver's entry: `pnputil` puts the stick's `vioser.inf` in, and the entry says `ok`
/// only when the driver store holds it and, when the port's device is there, the device runs it
/// (its service is the one the INF adds). A device that takes it only at the next start says
/// `later`, which the task neither restarts for nor counts as done.
pub fn serial_script() -> String {
    r#"# Guesthouse: puts virtio-win's serial driver on this disk into Windows, for the clipboard's port.
param([string]$Drive)
$Result = '@RESULT@'
$Version = '@VERSION@'
$Inf = '{0}:\@INF@' -f $Drive
if (-not $Drive -or -not (Test-Path $Inf)) { "$Result @FAILED@ 0xnoinf"; exit 0 }
& pnputil.exe /add-driver $Inf /install | Out-Null
$code = $LASTEXITCODE
# pnputil's word is not taken alone: the driver must be in Windows' driver store.
$store = Join-Path $env:windir 'System32\DriverStore\FileRepository'
if (-not (Get-ChildItem $store -Directory -Filter '@INF@_*' -ErrorAction SilentlyContinue)) {
  if ($code -ne 0 -and $code -ne @RESTART_EXIT@) { ("$Result @FAILED@ 0x{0:x8}" -f $code) }
  else { "$Result @FAILED@ 0xnostore" }
  exit 0
}
# The service the INF puts its device under: a device under it runs this driver.
$service = ''
if ((Get-Content -Raw $Inf) -match '(?im)^\s*AddService\s*=\s*"?([A-Za-z0-9_]+)') { $service = $Matches[1] }
$device = Get-CimInstance Win32_PnPEntity -ErrorAction SilentlyContinue |
  Where-Object { $_.PNPDeviceID -like '*@MODERN@*' -or $_.PNPDeviceID -like '*@TRANSITIONAL@*' } | Select-Object -First 1
# No port here: in the store is all there is to do, and a port added later takes it.
if (-not $device) { "$Result @OK@ $Version"; exit 0 }
$problem = [int]$device.ConfigManagerErrorCode
if ($problem -eq 0 -and $service -and $device.Service -eq $service) { "$Result @OK@ $Version" }
elseif ($problem -eq @NEEDS_RESTART@ -or $code -eq @RESTART_EXIT@) { "$Result @LATER@ $Version" }
elseif ($problem -eq 0) { "$Result @FAILED@ 0xotherdriver" }
else { "$Result @FAILED@ 0xproblem$problem" }
"#
    .replace("@RESULT@", &VIRTIO_SERIAL.result_line())
    .replace("@VERSION@", virtio_win::VERSION)
    .replace("@INF@", virtio_win::SERIAL.inf)
    .replace("@MODERN@", SERIAL_DEVICES[0])
    .replace("@TRANSITIONAL@", SERIAL_DEVICES[1])
    .replace("@RESTART_EXIT@", &RESTART_PENDING_EXIT.to_string())
    .replace("@NEEDS_RESTART@", &NEEDS_RESTART_PROBLEM.to_string())
    .replace("@OK@", OK)
    .replace("@LATER@", LATER)
    .replace("@FAILED@", FAILED)
}

/// The helper's entry: runs the helper's own install script from the stick, and says `ok` only
/// when the program is in Program Files and named in the machine's Run key, and the script found
/// the clipboard's port open to the people signed in (or no port yet to look at). The Run key
/// starts it at sign-in, so when someone is signed in and it is not running for them, it says
/// `sign-in`.
pub fn helper_script() -> String {
    r#"# Guesthouse: installs the clipboard's helper from this disk, for the start-time task.
param([string]$Drive, [switch]$AfterRestart)
$Result = '@RESULT@'
$Install = '{0}:\@INSTALL@' -f $Drive
if (-not $Drive -or -not (Test-Path $Install)) { "$Result @FAILED@ 0xnoscript"; exit 0 }
# FirstLogon already installs the agent separately. Update sticks have a run list.
if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'GHRUN.TXT')) {
    $agent = Join-Path $PSScriptRoot 'guesthouse-agent-install.ps1'
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $agent -Drive $Drive | Out-Null
    if ($LASTEXITCODE -ne 0) { "$Result @FAILED@ 0xagent"; exit 0 }
}
& powershell.exe -NoProfile -ExecutionPolicy Bypass -File $Install | Out-Null
$code = $LASTEXITCODE
if ($code -eq 3 -and !$AfterRestart) { "$Result restart ports"; exit 0 }
if ($code -notin 0,@PORT_CLOSED_EXIT@,@OLD_POLICY_EXIT@) { "$Result @FAILED@ exit-$code"; exit 0 }
# The install script's word is not taken alone: the program must be there and named to start.
$program = Join-Path $env:ProgramFiles '@PROGRAM@'
if (-not (Test-Path $program)) { "$Result @FAILED@ 0xnoprogram"; exit 0 }
$named = (Get-ItemProperty -Path '@RUN_KEY@' -Name '@RUN_NAME@' -ErrorAction SilentlyContinue).'@RUN_NAME@'
if ($named -ne ('"{0}"' -f $program)) { "$Result @FAILED@ 0xnorunkey"; exit 0 }
$version = @WITHOUT_OSMOSE@
if (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'GuesthouseOsmose.exe')) {
    $osmose = Join-Path $env:ProgramFiles 'Guesthouse\GuesthouseOsmose.exe'
    $task = Get-ScheduledTask -TaskName 'Guesthouse Osmose' -ErrorAction SilentlyContinue
    if (!(Test-Path -LiteralPath $osmose) -or !$task -or $task.Actions[-1].Execute -ne $osmose -or
        $task.Principal.RunLevel -ne 'Limited') { "$Result @FAILED@ 0xosmose"; exit 0 }
    $version = @WITH_OSMOSE@
}
# In, but a person's helper could not open the port: not in, as far as the Mac is concerned. The
# version is said all the same, for when the port opens later.
if ($code -eq @PORT_CLOSED_EXIT@) { "$Result @FAILED@ @PORT_CLOSED@-v$version"; exit 0 }
if ($code -eq @OLD_POLICY_EXIT@) { "$Result @FAILED@ @OLD_POLICY@-v$version"; exit 0 }
# Someone signed in before it was named does not have it until they sign in again.
$signedIn = @(Get-Process -Name explorer -ErrorAction SilentlyContinue).Count -gt 0
$running = @(Get-Process -Name guesthouse-clipboard -ErrorAction SilentlyContinue).Count -gt 0
if ($signedIn -and -not $running) { "$Result @OK@ @SIGN_IN@-v$version" } else { "$Result @OK@ @READY@-v$version" }
"#
    .replace("@RESULT@", &CLIPBOARD_HELPER.result_line())
    .replace("@INSTALL@", CLIPBOARD_INSTALL_FILE)
    .replace("@PROGRAM@", HELPER_PROGRAM)
    .replace("@RUN_KEY@", RUN_KEY)
    .replace("@RUN_NAME@", RUN_NAME)
    .replace("@PORT_CLOSED_EXIT@", &PORT_CLOSED_EXIT.to_string())
    .replace("@PORT_CLOSED@", PORT_CLOSED)
    .replace("@OLD_POLICY_EXIT@", &OLD_POLICY_EXIT.to_string())
    .replace("@OLD_POLICY@", OLD_POLICY)
    .replace("@WITHOUT_OSMOSE@", &HELPER_WITHOUT_OSMOSE.to_string())
    .replace("@WITH_OSMOSE@", &HELPER_WITH_OSMOSE.to_string())
    .replace("@OK@", OK)
    .replace("@SIGN_IN@", SIGN_IN)
    .replace("@READY@", READY)
    .replace("@FAILED@", FAILED)
}
