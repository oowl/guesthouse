# Takes everything of Guesthouse's out of this Windows: the agent's service, the helpers, the tasks and
# firewall rules, the display driver and the folders. Windows' own things and the drivers of the card,
# Remote Desktop and SSH stay as they are.
#
# Settings > Apps runs it from the folder it deletes, as whoever is signed in, and Guesthouse Tools'
# uninstaller (guest/windows-tools/setup.ps1) runs it with -Quiet. That one looks for the line about a
# restart at the end of what this says. Every step stands alone: what can't be done is said, and the
# rest goes on.
#
# The host of a Mac keeps two files of its own in the same folder. They stay, and so does what runs them.
#
# Windows PowerShell 5.1 runs this. Only ASCII, and nothing newer than 5.1.
[Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSReviewUnusedParameter', '', Justification = 'The functions use them.')]
param(
    # Doesn't keep the window open at the end.
    [switch]$Quiet,
    # Set when this has asked Windows for an administrator's rights, so that it asks once.
    [switch]$Asked,
    # The rest is for tests, which have places of their own.
    [string]$ProgramFolder = (Join-Path $env:ProgramFiles 'Guesthouse'),
    [string[]]$DataFolders = @((Join-Path $env:ProgramData 'Guesthouse'), 'C:\gpupv'),
    [string]$EntryKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools',
    [string]$RunKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run',
    [string]$SessionKey = 'HKLM:\SOFTWARE\Guesthouse\Session',
    [string]$PeopleFolder = "$env:SystemDrive\Users",
    [string]$PeopleKeys = 'Registry::HKEY_USERS',
    [string]$InfFolder = "$env:windir\INF"
)
$ErrorActionPreference = 'Stop'
$folders = @($ProgramFolder) + $DataFolders
$macFiles = 'guesthouse-clipboard.exe', 'guesthouse-start.ps1'
$restartNeeded = 3010
$state = @{ Restart = $false; DriverGone = $false }

# ---- Small things ----

# One step, which can fail without the others.
function Invoke-Step([string]$What, [scriptblock]$Work) {
    try { & $Work } catch { "${What}: $($_.Exception.Message)" }
}

# Runs one of Windows' own programs. 5.1 makes an error of each line such a program writes to its error
# stream, which would end the step, so they are read as words here.
function Invoke-Native([string]$Tool, [string[]]$Words) {
    $ErrorActionPreference = 'Continue'
    $said = @(& $Tool @Words 2>&1 | ForEach-Object { "$_".Trim() } | Where-Object { $_ }) -join ' '
    [pscustomobject]@{ Code = $LASTEXITCODE; Said = $said }
}

function Wait-Until([int]$Seconds, [scriptblock]$Check) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while (-not (& $Check)) {
        if ($clock.Elapsed.TotalSeconds -ge $Seconds) { return $false }
        Start-Sleep -Milliseconds 200
    }
    $true
}

# Whether this runs with an administrator's rights in force, or SYSTEM's: by the level Windows gives the
# process, which whoami names by number in every language.
function Test-Elevated {
    (Invoke-Native 'whoami.exe' @('/groups', '/fo', 'csv', '/nh')).Said -match 'S-1-16-(12288|16384)'
}

# Whether a text, a command line or a program's path, names something in Guesthouse's folders that is
# not one of the Mac's files.
function Test-NamesOurs([string]$Text) {
    foreach ($folder in $folders) {
        foreach ($found in [regex]::Matches($Text, '(?i)' + [regex]::Escape($folder.TrimEnd('\', '/')) + '[\\/](?<name>[^"''|<>]*)')) {
            $name = $found.Groups['name'].Value
            if (-not ($macFiles | Where-Object { $name -match ('(?i)^' + [regex]::Escape($_) + '(\s|$)') })) { return $true }
        }
    }
    $false
}

# ---- What runs ----

function Remove-Services {
    foreach ($name in 'GuesthouseAgentTrial', 'GuesthouseAgent') {
        Invoke-Step "the service $name" {
            if (-not (Get-Service -Name $name -ErrorAction SilentlyContinue)) { return }
            Stop-Service -Name $name -Force -NoWait -ErrorAction SilentlyContinue
            $stopped = Wait-Until 10 { "$((Get-Service -Name $name -ErrorAction SilentlyContinue).Status)" -eq 'Stopped' }
            if (-not $stopped) {
                $process = (Get-CimInstance -ClassName Win32_Service -Filter "Name='$name'").ProcessId
                if ($process) { Stop-Process -Id $process -Force -ErrorAction SilentlyContinue }
            }
            $deleted = Invoke-Native 'sc.exe' @('delete', $name)
            if ($deleted.Code -ne 0) { throw $deleted.Said }
            "The service $name is removed"
        }
    }
}

function Remove-SignInValues {
    foreach ($name in 'GuesthouseSession', 'GuesthouseApp') {
        Invoke-Step "$name at sign-in" {
            if ($null -eq (Get-ItemProperty -LiteralPath $RunKey -Name $name -ErrorAction SilentlyContinue).$name) { return }
            Remove-ItemProperty -LiteralPath $RunKey -Name $name
            "$name no longer starts at sign-in"
        }
    }
}

# Only takes them away and stops none: one of them may be what runs this.
function Remove-Tasks {
    foreach ($task in @(Get-ScheduledTask)) {
        $isOurs = $task.TaskName -match '^(gpupv|guesthouse)-'
        foreach ($action in @($task.Actions)) {
            if ((Test-NamesOurs "$($action.Execute)") -or (Test-NamesOurs "$($action.Arguments)")) { $isOurs = $true }
        }
        if (-not $isOurs) { continue }
        Invoke-Step "the task $($task.TaskName)" {
            Unregister-ScheduledTask -InputObject $task -Confirm:$false
            "The task $($task.TaskName) is removed"
        }
    }
}

# Ends Guesthouse's programs and scripts, but not this and what started it, as the uninstaller is a
# program in the same folder.
function Stop-Processes {
    $all = @(Get-CimInstance -ClassName Win32_Process)
    $spared = New-Object System.Collections.Generic.List[int]
    $at = $PID
    while ($at -and -not $spared.Contains($at)) {
        $spared.Add($at)
        $at = [int]($all | Where-Object { $_.ProcessId -eq $at } | Select-Object -First 1).ParentProcessId
    }
    $ours = @($all | Where-Object {
            if ($spared.Contains([int]$_.ProcessId)) { return $false }
            if ($_.ExecutablePath -and (Test-NamesOurs $_.ExecutablePath)) { return $true }
            # Only a PowerShell that runs a script there, not one that has the path in some other word.
            if ('powershell.exe', 'pwsh.exe' -notcontains $_.Name) { return $false }
            foreach ($run in [regex]::Matches("$($_.CommandLine)", '(?i)(?:-File\s+|&\s*)(?:"(?<path>[^"]+)"|''(?<path>[^'']+)''|(?<path>[^\s"'']+))')) {
                if (Test-NamesOurs $run.Groups['path'].Value) { return $true }
            }
            $false
        })
    foreach ($process in $ours) {
        Invoke-Step "$($process.Name) ($($process.ProcessId))" {
            Stop-Process -Id $process.ProcessId -Force
            "Ended $($process.Name) ($($process.ProcessId))"
        }
    }
    # Their files can only go once they have.
    $ids = @($ours | ForEach-Object { $_.ProcessId })
    if ($ids.Count -gt 0) { [void](Wait-Until 5 { -not (Get-Process -Id $ids -ErrorAction SilentlyContinue) }) }
}

# ---- The display driver ----

# What pnputil's exit code means here. Throws its own words for one that isn't a success.
function Invoke-PnpUtil([string[]]$Words) {
    $done = Invoke-Native 'pnputil.exe' $Words
    if ($done.Code -eq $restartNeeded) { $state.Restart = $true } elseif ($done.Code -ne 0) { throw "pnputil said $($done.Code): $($done.Said)" }
    $state.DriverGone = $true
}

# The certificates in one of this machine's stores that the check picks.
function Remove-Certificates([string]$Store, [scriptblock]$Check) {
    foreach ($certificate in @(Get-ChildItem -Path "Cert:\LocalMachine\$Store" -ErrorAction SilentlyContinue | Where-Object $Check)) {
        $path = "Cert:\LocalMachine\$Store\$($certificate.Thumbprint)"
        Invoke-Step "the certificate $($certificate.Thumbprint) in $Store" {
            if ($Store -eq 'My') { Remove-Item -Path $path -DeleteKey } else { Remove-Item -Path $path }
            "The certificate $($certificate.Thumbprint) is removed from $Store"
        }
    }
}

# After the tasks and processes, which would make its display the only one again. The device goes
# before the package, so that Windows goes back to its basic display by itself.
function Remove-DisplayDriver {
    foreach ($folder in $DataFolders) {
        Invoke-Step 'take-over.txt' { Remove-IfThere (Join-Folder $folder 'take-over.txt') }
    }
    Invoke-Step 'the display device' {
        foreach ($device in @(Get-PnpDevice -Class Display -ErrorAction SilentlyContinue)) {
            $ids = @((Get-PnpDeviceProperty -InstanceId $device.InstanceId -KeyName DEVPKEY_Device_HardwareIds -ErrorAction SilentlyContinue).Data)
            if ($ids -notcontains 'Root\GuesthouseDisplay') { continue }
            Invoke-Step "the display device $($device.InstanceId)" {
                Invoke-PnpUtil @('/remove-device', $device.InstanceId)
                "The display device $($device.InstanceId) is removed"
            }
        }
    }
    # Windows names the package oemN.inf, and the catalog's name in it reads the same in every language.
    Invoke-Step 'the display driver' {
        foreach ($inf in @(Get-ChildItem -LiteralPath $InfFolder -Filter 'oem*.inf' -File -ErrorAction SilentlyContinue)) {
            $text = "$(Get-Content -LiteralPath $inf.FullName -Raw -ErrorAction SilentlyContinue)"
            if ($text -notmatch '(?im)^\s*CatalogFile[^=\r\n]*=\s*"?GuesthouseDisplay\.cat"?\s*(;.*)?$') { continue }
            Invoke-Step "the display driver $($inf.Name)" {
                Invoke-PnpUtil @('/delete-driver', $inf.Name, '/uninstall', '/force')
                "The display driver $($inf.Name) is removed"
            }
        }
    }
    # The publisher the setup had Windows trust, if it did.
    $publisher = "$(Get-Content -LiteralPath (Join-Folder $ProgramFolder 'publisher.txt') -TotalCount 1 -ErrorAction SilentlyContinue)".Trim()
    if ($publisher -match '^[0-9A-Fa-f]{40}$') { Remove-Certificates 'TrustedPublisher' { $_.Thumbprint -eq $publisher } }
    # What a driver signed on this machine was signed with.
    foreach ($store in 'Root', 'TrustedPublisher', 'My') {
        Remove-Certificates $store { "$($_.Subject)" -like '*Guesthouse display driver, this machine only*' }
    }
    if ($state.DriverGone -and -not $state.Restart) { 'Windows shows its basic display now, or after a restart' }
}

function Remove-FirewallRules {
    foreach ($name in 'gpupv-agent', 'gpupv-files', 'gpupv-app-windows') {
        Invoke-Step "the firewall rule $name" {
            $rules = @(Get-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue)
            if ($rules.Count -eq 0) { return }
            foreach ($rule in $rules) { Remove-NetFirewallRule -InputObject $rule }
            "The firewall rule $name is removed"
        }
    }
}

# ---- Folders ----

# Join-Path asks for the drive to be there, which a folder from a parameter may not have.
function Join-Folder([string]$Folder, [string]$Name) { [IO.Path]::Combine($Folder, $Name) }

function Remove-IfThere([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $file = New-Object System.IO.FileInfo $Path
    if ($file.IsReadOnly) { $file.IsReadOnly = $false }
    [IO.File]::Delete($Path)
}

function Test-IsLink($Item) { [bool]($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) }

# Deletes a folder and what is in it, and gives the paths that wouldn't go, the deepest first. A link is
# taken away itself and never gone through. With -KeepMacs the Mac's files at its top stay.
function Remove-Tree([string]$Path, [switch]$KeepMacs) {
    foreach ($item in @(Get-ChildItem -LiteralPath $Path -Force -ErrorAction SilentlyContinue)) {
        if ($KeepMacs -and $macFiles -contains $item.Name) { continue }
        if ($item -is [IO.DirectoryInfo]) {
            if (Test-IsLink $item) { try { [IO.Directory]::Delete($item.FullName) } catch { $item.FullName } } else { Remove-Tree $item.FullName }
        } else {
            try { Remove-IfThere $item.FullName } catch { $item.FullName }
        }
    }
    if ($KeepMacs -and (Test-HasMacs $Path)) { return }
    try { [IO.Directory]::Delete($Path) } catch { $Path }
}

function Test-HasMacs([string]$Folder) {
    [bool]($macFiles | Where-Object { Test-Path -LiteralPath (Join-Folder $Folder $_) })
}

# Has Windows delete these at its next start, in this order.
function Remove-AtRestart([string[]]$Paths) {
    if (-not ('Guesthouse.AtRestart' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
namespace Guesthouse {
    public static class AtRestart {
        const int DelayUntilReboot = 4;
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        static extern bool MoveFileExW(string from, IntPtr to, int flags);
        public static void Delete(string path) {
            if (!MoveFileExW(path, IntPtr.Zero, DelayUntilReboot)) throw new Win32Exception();
        }
    }
}
'@
    }
    foreach ($path in $Paths) {
        # Under a name of its own, so that what is installed again before the restart isn't deleted.
        $aside = $path
        if (Test-Path -LiteralPath $path -PathType Leaf) {
            $aside = '{0}.old-{1}' -f $path, [DateTime]::UtcNow.Ticks
            try { [IO.File]::Move($path, $aside) } catch { $aside = $path }
        }
        [Guesthouse.AtRestart]::Delete($aside)
    }
}

function Remove-Folders {
    foreach ($folder in $folders) {
        Invoke-Step $folder {
            $item = if (Test-Path -LiteralPath $folder) { Get-Item -LiteralPath $folder -Force }
            if (-not $item) { return }
            if (Test-IsLink $item) {
                [IO.Directory]::Delete($folder)
                "$folder was a link and is removed"
                return
            }
            $left = @(Remove-Tree $folder -KeepMacs)
            if ($left.Count -gt 0) {
                Remove-AtRestart $left
                "$folder goes when Windows restarts"
            }
            if (Test-HasMacs $folder) { "$folder stays with the Mac's files in it" } elseif ($left.Count -eq 0) { "$folder is removed" }
        }
    }
}

# What each person's own Guesthouse kept. These folders are theirs to change, so a link on the way there
# is not followed: this has rights over places they don't.
function Remove-PeoplesOwn {
    foreach ($person in @(Get-ChildItem -LiteralPath $PeopleFolder -Directory -Force -ErrorAction SilentlyContinue)) {
        Invoke-Step "what Guesthouse kept for $($person.Name)" {
            $path = $person.FullName
            if (Test-IsLink $person) { return }
            foreach ($part in 'AppData', 'Local', 'Guesthouse') {
                $path = Join-Folder $path $part
                if (-not (Test-Path -LiteralPath $path)) { return }
                if (Test-IsLink (Get-Item -LiteralPath $path -Force)) { return }
            }
            $left = @(Remove-Tree $path)
            if ($left.Count -gt 0) { throw "$($left.Count) of its files are in use and stay" }
            "What Guesthouse kept for $($person.Name) is removed"
        }
    }
    foreach ($hive in @(Get-ChildItem -LiteralPath $PeopleKeys -ErrorAction SilentlyContinue)) {
        Invoke-Step "Guesthouse's settings of $($hive.PSChildName)" {
            $key = "$PeopleKeys\$($hive.PSChildName)\Software\Guesthouse\GuestApp"
            if (-not (Test-Path -LiteralPath $key)) { return }
            Remove-Item -LiteralPath $key -Recurse -Force
            "Guesthouse's settings of $($hive.PSChildName) are removed"
        }
    }
}

# ---- All of it ----

if (-not (Test-Elevated)) {
    if ($Asked) { 'Guesthouse guest tools need an administrator to uninstall them'; return }
    $words = '-NoProfile -ExecutionPolicy Bypass -File "{0}" -Asked' -f $PSCommandPath
    if ($Quiet) { $words += ' -Quiet' }
    try { Start-Process -FilePath 'powershell.exe' -Verb RunAs -ArgumentList $words } catch {
        "Guesthouse guest tools stay: $($_.Exception.Message)"
    }
    return
}

# A folder that is some process's working folder can't be deleted, and Windows counts the process's own,
# which Set-Location leaves alone.
Invoke-Step 'the working folder' {
    Set-Location -LiteralPath $env:SystemRoot
    [IO.Directory]::SetCurrentDirectory($env:SystemRoot)
}
Remove-Services
Invoke-Step 'the session key' {
    if (Test-Path -LiteralPath $SessionKey) { Remove-Item -LiteralPath $SessionKey -Recurse -Force }
}
Remove-SignInValues
Invoke-Step 'the tasks' { Remove-Tasks }
Invoke-Step 'the processes' { Stop-Processes }
Invoke-Step 'the display driver' { Remove-DisplayDriver }
Remove-FirewallRules
Remove-Folders
Invoke-Step 'what people had' { Remove-PeoplesOwn }
Invoke-Step 'the entry in Settings > Apps' {
    if (Test-Path -LiteralPath $EntryKey) { Remove-Item -LiteralPath $EntryKey -Recurse -Force }
}
'Guesthouse guest tools are uninstalled'
if ($state.Restart) { 'Windows has to restart to finish taking the display driver out' }
if (-not $Quiet) { Start-Sleep -Seconds 5 }
