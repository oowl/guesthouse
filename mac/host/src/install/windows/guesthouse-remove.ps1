# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
# Usage (elevated): powershell -NoProfile -ExecutionPolicy Bypass -File "C:\Program Files\Guesthouse\guesthouse-remove.ps1" [-RemoveCertificate] [-DisableTestSigning]
#Requires -RunAsAdministrator
param([switch]$RemoveCertificate, [switch]$DisableTestSigning, [switch]$ResetPortClassOnly)
$ErrorActionPreference = 'Stop'
$root = Join-Path $env:ProgramFiles 'Guesthouse'
$data = 'C:\ProgramData\Guesthouse'
$graphics = Join-Path $root 'Graphics'
$record = 'HKLM:\SOFTWARE\Guesthouse\MacSetup'
$script:failed = $false

# Undo only the old Mac installer's exact class-wide grant. A custom class
# policy belongs to its administrator. Device objects are recreated at reboot.
function Reset-PortClass {
    Add-Type -Namespace Guesthouse -Name LegacyPort -MemberDefinition @'
[DllImport("setupapi.dll", SetLastError=true, CharSet=CharSet.Unicode)]
public static extern bool SetupDiGetClassRegistryPropertyW(ref Guid guid, uint property, out uint type,
    byte[] buffer, uint size, out uint needed, string machine, IntPtr reserved);
[DllImport("setupapi.dll", SetLastError=true, CharSet=CharSet.Unicode)]
public static extern bool SetupDiSetClassRegistryPropertyW(ref Guid guid, uint property,
    byte[] buffer, uint size, string machine, IntPtr reserved);
'@
    $guid = [Guid]'6FDE7547-1B65-48ae-B628-80BE62016026'
    $buffer = New-Object byte[] 4096
    [uint32]$type = 0
    [uint32]$size = 0
    $read = [Guesthouse.LegacyPort]::SetupDiGetClassRegistryPropertyW([ref]$guid, 0x17, [ref]$type,
        $buffer, $buffer.Length, [ref]$size, $null, [IntPtr]::Zero)
    if (!$read) {
        $errorCode = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
        # Nothing to undo: Windows has no such class, or the class has no policy of its own.
        # The last is SetupAPI's own code, from setupapi.h, for a class without a registry key.
        $ERROR_FILE_NOT_FOUND = 2; $ERROR_INVALID_DATA = 13
        $ERROR_KEY_DOES_NOT_EXIST = 0xE0000204
        if ($errorCode -in $ERROR_FILE_NOT_FOUND,$ERROR_INVALID_DATA,$ERROR_KEY_DOES_NOT_EXIST) { return }
        throw "Cannot read VirtIO class security ($errorCode)"
    }
    $descriptor = New-Object Security.AccessControl.RawSecurityDescriptor $buffer, 0
    $legacy = New-Object Security.AccessControl.RawSecurityDescriptor 'D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)'
    if ($descriptor.GetSddlForm('Access') -ne $legacy.GetSddlForm('Access')) {
        'Kept existing VirtIO class policy'
        return
    }
    $value = [Text.Encoding]::Unicode.GetBytes('D:P(A;;GA;;;SY)(A;;GA;;;BA)' + [char]0)
    if (![Guesthouse.LegacyPort]::SetupDiSetClassRegistryPropertyW([ref]$guid, 0x18,
        $value, $value.Length, $null, [IntPtr]::Zero)) { throw 'Cannot reset VirtIO class security' }
    if ($ResetPortClassOnly) { exit 3 }
    'Removed old interactive VirtIO class grant. Restart Windows to renew device objects.'
}
if ($ResetPortClassOnly) { Reset-PortClass; exit 0 }

function Remove-Part([string]$name, [scriptblock]$action) {
    try { & $action; "Removed $name" }
    catch { $script:failed = $true; Write-Warning "Could not remove $name. $($_.Exception.Message)" }
}
function Remove-File([string]$path) {
    if (Test-Path -LiteralPath $path -PathType Leaf) {
        Remove-Part $path { [IO.File]::Delete($path) }
    }
}
function Assert-Directory([string]$path) {
    if ((Test-Path -LiteralPath $path) -and
        ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Refusing a redirected directory. $path"
    }
}

$update = Join-Path $env:ProgramFiles 'GuesthouseAgentUpdate'
foreach ($dir in $root,$data,$graphics,$update) { Assert-Directory $dir }
if (Test-Path -LiteralPath "$update\pending") { throw 'Finish the pending helper update before removal.' }
if (Get-ScheduledTask -TaskPath '\' -TaskName GuesthouseFinishLogon -ErrorAction SilentlyContinue) {
    throw 'Finish the pending setup sign-in cleanup before removal.'
}
$cert = "$graphics\driver\ruxn-driver.cer"
$thumb = $null
if ($RemoveCertificate -and (Test-Path -LiteralPath $cert -PathType Leaf)) {
    $thumb = (New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $cert).Thumbprint
}

# The Graphics uninstaller checks ownership of both decoder registrations,
# unregisters them via media.ps1, removes resize, the driver and its Apps entry.
$uninstall = "$graphics\uninstall.exe"
if (Test-Path -LiteralPath $uninstall -PathType Leaf) {
    $result = Start-Process -FilePath $uninstall -ArgumentList '--uninstall','--silent' -Wait -PassThru
    if ($result.ExitCode -notin 0,3010) { throw 'Graphics removal failed. Repair Guesthouse Graphics and retry.' }
    'Removed Guesthouse Graphics, display resize and decoder registrations'
} elseif (Test-Path -LiteralPath "$graphics\media.ps1") {
    & "$graphics\media.ps1" uninstall
    'Removed decoder registrations. Repair Guesthouse Graphics to remove the remaining driver files.'
    $script:failed = $true
} else { 'Guesthouse Graphics uninstaller absent. Check Installed apps for older drivers.' }

foreach ($taskName in 'GuesthouseStart','GuesthouseAgentRestart','GuesthouseAgent','Guesthouse Clipboard Resume','Guesthouse Osmose','Guesthouse Display Resize','gpupv-share') {
    $task = Get-ScheduledTask -TaskPath '\' -TaskName $taskName -ErrorAction SilentlyContinue
    if ($task) {
        Remove-Part "task $taskName" {
            if ($task.State -eq 'Running') { Stop-ScheduledTask -InputObject $task }
            Unregister-ScheduledTask -InputObject $task -Confirm:$false
        }
    }
}
$run = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
if (Get-ItemProperty "HKLM:\$run" -Name GuesthouseClipboard -ErrorAction SilentlyContinue) {
    Remove-Part 'GuesthouseClipboard startup' { Remove-ItemProperty "HKLM:\$run" -Name GuesthouseClipboard }
}
foreach ($hive in Get-ChildItem 'Registry::HKEY_USERS') {
    $key = "Registry::$($hive.Name)\$run"
    if (Get-ItemProperty $key -Name GuesthouseFirstStart -ErrorAction SilentlyContinue) {
        Remove-Part 'GuesthouseFirstStart startup' { Remove-ItemProperty $key -Name GuesthouseFirstStart }
    }
}
Remove-File "$root\guesthouse-osmose-logon.ps1"
Remove-File "$env:LOCALAPPDATA\guesthouse-first-start.ps1"
foreach ($helper in 'GuesthouseOsmose','guesthouse-clipboard','GuesthouseResize') {
    $path = "$root\$helper.exe"
    foreach ($process in @(Get-Process -Name $helper -ErrorAction SilentlyContinue)) {
        if ($process.Path -eq $path) { $process.Kill(); [void]$process.WaitForExit(5000) }
    }
    Remove-File $path
}
foreach ($file in 'guesthouse-start.ps1','guesthouse-agent.ps1','agent.log','lean-setup.log') { Remove-File "$data\$file" }
foreach ($file in 'restart.ps1','guesthouse-agent.ps1.new','guesthouse-agent.ps1.old','previous','failed','confirmed','cancelled') {
    Remove-File "$update\$file"
}
if (Get-NetFirewallRule -Name 'Guesthouse-OpenSSH-In' -ErrorAction SilentlyContinue) {
    Remove-Part 'Guesthouse SSH firewall rule' { Remove-NetFirewallRule -Name 'Guesthouse-OpenSSH-In' }
}
$saved = Get-ItemProperty -LiteralPath $record -ErrorAction SilentlyContinue
if ($saved.AddedSsh -eq 1 -and (Get-Service sshd -ErrorAction SilentlyContinue)) {
    Remove-Part 'automatic start of the added SSH service' {
        Stop-Service sshd -Force
        Set-Service sshd -StartupType Disabled
    }
}
if ($saved.Rdp -eq 1) {
    Remove-Part 'changes to Remote Desktop' {
        $ts = 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server'
        Set-ItemProperty $ts fDenyTSConnections $saved.Deny -Type DWord
        Set-ItemProperty "$ts\WinStations\RDP-Tcp" UserAuthentication $saved.Nla -Type DWord
        Get-NetFirewallRule -Group '@FirewallAPI.dll,-28752' | Where-Object {
            $_.Name -in $saved.DisabledRules
        } | Disable-NetFirewallRule
    }
} else { 'Kept existing Remote Desktop settings without a saved previous state' }
Reset-PortClass

# Never look up a certificate by a shared subject name. Do not remove
# trust while Windows still has a package signed by this test driver key.
if ($RemoveCertificate -or $DisableTestSigning) {
    $installed = Get-ChildItem "$env:windir\INF" -Filter 'oem*.inf' |
        Select-String -Pattern '^\s*CatalogFile\s*=\s*ruxnwddm-full\.cat\s*$' -List
    if ($installed) { throw 'A Guesthouse driver remains. Kept its certificate and test signing.' }
}
if ($RemoveCertificate -and $thumb) {
    foreach ($store in 'Root','TrustedPublisher') {
        $path = "Cert:\LocalMachine\$store\$thumb"
        if (Test-Path -LiteralPath $path) { Remove-Part "$store certificate $thumb" { Remove-Item -LiteralPath $path } }
    }
} else { 'Kept certificates. Removal requires -RemoveCertificate and the installed driver certificate.' }
if ($DisableTestSigning) {
    Remove-Part 'test signing' {
        & bcdedit.exe /set testsigning off | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'bcdedit failed' }
    }
} else { 'Kept test signing. Other test drivers may need it.' }
'Kept any previous Desktop copies and shortcuts backed up under LocalAppData\Guesthouse\Previous Startup.'
'Kept VirtIO storage/network/serial drivers, Windows capabilities, other profiles and personal files.'
'Kept account, sign-in, power, WebClient, Lean and Defender preferences. Share mappings expire on sign-out.'
'Restart Windows to release port permissions and finish driver removal.'
if ($script:failed) { exit 1 }
if ($saved) { Remove-Item -LiteralPath $record }
Remove-File $PSCommandPath
if ($script:failed) { exit 1 }
