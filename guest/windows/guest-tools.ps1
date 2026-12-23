# Puts Guesthouse's own part in a Windows guest and keeps it current: its program and scripts, the
# service that runs the agent, the helper each session starts, and the entry in Settings > Apps.
#
# Run by the host at every start as text through the agent (SYSTEM), and by Guesthouse Tools' setup
# from the install folder. Either sets these first:
#   $files    file name to bytes: guesthouse-guest.exe and the scripts that go with it
#   $refresh  relative path to bytes: files written only where the guest has them already
#   $version  the version all of this is from
# The host also sets $alsoStartsPc for a Windows on a drive of the PC, which starts the PC itself too. A
# C:\gpupv there is that Windows' own, so it stays, and so does what runs from it.
#
# Its last line is the answer: what was done, notes on the way, and the process that did it. The host
# goes by its first words (linux/app-core/src/actions/guest_tools.rs).
#
# It may be cut off at any point, by a power cut or the host's time limit, and must then have left an
# agent that works. So a file gets its name only once it is whole on the disk, nothing the running agent
# needs goes before another one has shown it works, and the change of the service's program is
# handover.ps1's, in a task of its own, as it stops the agent this runs in.
#
# Windows PowerShell 5.1 runs this. Only ASCII, and nothing newer than 5.1.
$ErrorActionPreference = 'Stop'

$programs = Join-Path $env:ProgramFiles 'Guesthouse'
$data = Join-Path $env:ProgramData 'Guesthouse'
# Where guests from before 0.18 have both, or nothing where that folder is no business of ours.
$old = if ($alsoStartsPc) { '' } else { 'C:\gpupv' }
$mainProgram = 'guesthouse-guest.exe'
$windowApp = 'guesthouse-guest-app.exe'
$serviceName = 'GuesthouseAgent'
$trialName = 'GuesthouseAgentTrial'
$agentTask = 'gpupv-agent'
$handoverTask = 'guesthouse-handover'
$entryKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools'
$runKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
# Tasks of older guests, whose work the session's helper does now.
$replacedTasks = 'gpupv-setmode', 'guesthouse-display', 'gpupv-clipboard', 'gpupv-files', 'gpupv-window-size',
    'gpupv-app-windows', 'gpupv-idle-input', 'gpupv-share', 'ghdisplay', 'ghsetmode', 'ghapply-display'
# The agent's answer is 220 characters wide, and a longer one comes back on two lines.
$longestAnswer = 219
$notes = New-Object System.Collections.Generic.List[string]

# Whether the first build is later than the second, in the order the hosts have (later_build in
# shared/update-check). What isn't A.B.C, A.B.C-PRE or either with +BUILD is never later, nor is
# anything later than it. Uses nothing else here: a test loads it alone.
function Test-LaterBuild([string]$Build, [string]$Than) {
    $form = '^\s*([0-9]+)\.([0-9]+)\.([0-9]+)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+.*)?\s*$'
    $left = [regex]::Match($Build, $form)
    $right = [regex]::Match($Than, $form)
    if (-not $left.Success -or -not $right.Success) { return $false }
    foreach ($place in 1, 2, 3) {
        $difference = [bigint]::Compare([bigint]::Parse($left.Groups[$place].Value), [bigint]::Parse($right.Groups[$place].Value))
        if ($difference -ne 0) { return $difference -gt 0 }
    }
    # The same three numbers: a release comes after all of its pre-releases.
    if (-not $left.Groups[4].Success -or -not $right.Groups[4].Success) {
        return (-not $left.Groups[4].Success) -and $right.Groups[4].Success
    }
    $leftParts = $left.Groups[4].Value.Split('.')
    $rightParts = $right.Groups[4].Value.Split('.')
    for ($at = 0; $at -lt [Math]::Min($leftParts.Length, $rightParts.Length); $at++) {
        $leftIsNumber = $leftParts[$at] -match '^[0-9]+$'
        $rightIsNumber = $rightParts[$at] -match '^[0-9]+$'
        # A number comes before a word.
        if ($leftIsNumber -ne $rightIsNumber) { return $rightIsNumber }
        if ($leftIsNumber) {
            $difference = [bigint]::Compare([bigint]::Parse($leftParts[$at]), [bigint]::Parse($rightParts[$at]))
        } else {
            $difference = [string]::CompareOrdinal($leftParts[$at], $rightParts[$at])
        }
        if ($difference -ne 0) { return $difference -gt 0 }
    }
    $leftParts.Length -gt $rightParts.Length
}

# ---- Small things ----

# Runs one of Windows' own programs. 5.1 makes an error of each line such a program writes to its error
# stream, which would end this run, so they are read as words here.
function Invoke-Native([string]$Tool, [string[]]$Words) {
    $ErrorActionPreference = 'Continue'
    $said = @(& $Tool @Words 2>&1 | ForEach-Object { "$_".Trim() }) -join ' '
    [pscustomobject]@{ Code = $LASTEXITCODE; Said = $said }
}

# Does it, and again for a few seconds while it fails: a virus scanner holds a new file for a moment.
function Invoke-Patiently([scriptblock]$Work) {
    for ($try = 1; ; $try++) {
        try { & $Work; return } catch { if ($try -ge 10) { throw } }
        Start-Sleep -Milliseconds 300
    }
}

# Waits until the check says true. Whether it did in time, by a clock that nobody can set.
function Wait-Until([int]$Seconds, [scriptblock]$Check) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while (-not (& $Check)) {
        if ($clock.Elapsed.TotalSeconds -ge $Seconds) { return $false }
        Start-Sleep -Milliseconds 200
    }
    $true
}

function Get-BytesHash([byte[]]$Bytes) {
    $stream = New-Object System.IO.MemoryStream(, $Bytes)
    (Get-FileHash -Algorithm SHA256 -InputStream $stream).Hash
}

function Test-SameBytes([string]$Path, [byte[]]$Bytes) {
    $file = New-Object System.IO.FileInfo $Path
    $file.Exists -and $file.Length -eq $Bytes.Length -and
        (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash -eq (Get-BytesHash $Bytes)
}

function Test-Signed([string]$Path) {
    (Get-AuthenticodeSignature -LiteralPath $Path).Status -eq 'Valid'
}

function Remove-File([string]$Path) {
    try {
        $file = New-Object System.IO.FileInfo $Path
        if ($file.Exists -and $file.IsReadOnly) { $file.IsReadOnly = $false }
        [IO.File]::Delete($Path)
    } catch { }
    -not (Test-Path -LiteralPath $Path)
}

# Deletes a folder and what is in it, as much as can be, and never goes through a link: that is only
# taken away itself. Whether all of it is gone.
function Remove-Folder([string]$Path) {
    foreach ($item in @(Get-ChildItem -LiteralPath $Path -Force -ErrorAction SilentlyContinue)) {
        $isFolder = $item -is [IO.DirectoryInfo]
        if ($isFolder -and -not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            [void](Remove-Folder $item.FullName)
        } elseif ($isFolder) {
            try { [IO.Directory]::Delete($item.FullName) } catch { }
        } else {
            [void](Remove-File $item.FullName)
        }
    }
    try { [IO.Directory]::Delete($Path) } catch { }
    -not (Test-Path -LiteralPath $Path)
}

function Get-RegistryValue([string]$Key, [string]$Name) {
    (Get-ItemProperty -LiteralPath $Key -Name $Name -ErrorAction SilentlyContinue).$Name
}

function Set-RegistryValue([string]$Key, [string]$Name, $Value, [string]$Kind = 'String') {
    New-ItemProperty -LiteralPath $Key -Name $Name -Value $Value -PropertyType $Kind -Force | Out-Null
}

# ---- Files ----

# Writes a file whole and has the disk take it, not only Windows' memory: a rename can reach the disk
# before the bytes do, and a power cut then leaves an empty file under the good name.
function Write-Flushed([string]$Path, [byte[]]$Bytes, [string]$Mode = 'Create') {
    $stream = [IO.File]::Open($Path, $Mode, 'Write', 'None')
    try {
        $stream.Write($Bytes, 0, $Bytes.Length)
        $stream.Flush($true)
    } finally { $stream.Dispose() }
}

# The name a file has while it is written: beside its place, and with its own ending, by which
# Windows knows how to read a signature.
function Get-PartName([string]$Path) {
    Join-Path (Split-Path -Parent $Path) ('part-' + (Split-Path -Leaf $Path))
}

# Gives a written file its place. A program that runs can't be written over but can be renamed, so it
# steps aside, under the name windows/setup's archive.rs knows as well, and goes at the next start.
function Move-IntoPlace([string]$Part, [string]$Path) {
    $there = New-Object System.IO.FileInfo $Path
    if (-not $there.Exists) { [IO.File]::Move($Part, $Path); return }
    # A copy from a disc is read-only.
    if ($there.IsReadOnly) { $there.IsReadOnly = $false }
    if ($there.Extension -ne '.exe') {
        [IO.File]::Replace($Part, $Path, [NullString]::Value)
        return
    }
    $aside = '{0}.old-{1}' -f $Path, [DateTime]::UtcNow.Ticks
    [IO.File]::Move($Path, $aside)
    try { [IO.File]::Move($Part, $Path) } catch {
        [IO.File]::Move($aside, $Path)
        throw
    }
}

# Programs set aside by an earlier run, once nothing runs them, and what a cut-off run was writing.
function Clear-Leftovers {
    foreach ($file in @(Get-ChildItem -LiteralPath $programs -File -Force)) {
        if ($file.Name -match '\.exe\.old-[0-9]+$' -or $file.Name -like 'part-*') { [void](Remove-File $file.FullName) }
    }
}

# A signed program, which Guesthouse Tools' setup put there, isn't given up for an unsigned one unless
# that is of a later version. With no version to tell by, the one sent goes in.
function Test-KeepsSigned([string]$Path, [string]$Part, [string]$Installed) {
    if (-not $Installed -or (Test-LaterBuild "$version" $Installed)) { return $false }
    (Test-Path -LiteralPath $Path) -and (Test-Signed $Path) -and -not (Test-Signed $Part)
}

# Writes the files sent where the guest's differ. All are on the disk before the first takes its place,
# so a full disk leaves the old ones together. Says whether the program is a new one, which with
# $LeaveMain doesn't get its place yet.
function Install-Files([string]$Installed, [bool]$LeaveMain) {
    if (-not $files) { return $false }
    $names = @($files.Keys | Sort-Object { $_ -ne $mainProgram }, { $_ })
    foreach ($name in $names) {
        if (-not $files[$name] -or $files[$name].Length -eq 0) { throw "$name came with nothing in it" }
    }
    $ready = @()
    $newProgram = $false
    try {
        foreach ($name in $names) {
            $path = Join-Path $programs $name
            if (Test-SameBytes $path $files[$name]) { continue }
            $part = Get-PartName $path
            $ready += @{ Name = $name; Part = $part; Path = $path }
            Write-Flushed $part $files[$name]
        }
        foreach ($file in $ready) {
            if ($file.Name -like '*.exe' -and (Test-KeepsSigned $file.Path $file.Part $Installed)) {
                $notes.Add("kept the signed $($file.Name)")
                continue
            }
            if ($file.Name -eq $mainProgram) {
                $newProgram = $true
                if ($LeaveMain) { continue }
            }
            Invoke-Patiently { Move-IntoPlace $file.Part $file.Path }
        }
    } finally {
        foreach ($file in $ready) { [void](Remove-File $file.Part) }
    }
    $newProgram
}

# Files other parts of Guesthouse put in the guest, brought up to date where they are.
function Update-Refreshed {
    if (-not $refresh) { return }
    foreach ($name in @($refresh.Keys | Sort-Object)) {
        $path = Join-Path $programs $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf) -or (Test-SameBytes $path $refresh[$name])) { continue }
        $part = Get-PartName $path
        try {
            Write-Flushed $part $refresh[$name]
            Invoke-Patiently { Move-IntoPlace $part $path }
        } finally { [void](Remove-File $part) }
        $notes.Add("refreshed $name")
    }
}

# A copy of the program under the name that tells it its part. The name has the start of the bytes'
# hash, so a file of that name with other bytes is a broken one.
function Install-Copy([string]$Part, [byte[]]$Bytes) {
    $hash = (Get-BytesHash $Bytes).Substring(0, 12).ToLowerInvariant()
    $path = Join-Path $programs "guesthouse-$Part-$hash.exe"
    if (-not (Test-SameBytes $path $Bytes)) {
        $written = Get-PartName $path
        try {
            Write-Flushed $written $Bytes
            Invoke-Patiently { Move-IntoPlace $written $path }
        } finally { [void](Remove-File $written) }
    }
    $path
}

# Copies of other programs, but those still running.
function Remove-OtherCopies([string]$Part, [string]$Keep) {
    foreach ($file in @(Get-ChildItem -LiteralPath $programs -File -Force -Filter "guesthouse-$Part*.exe")) {
        if ($file.FullName -ne $Keep) { [void](Remove-File $file.FullName) }
    }
}

# ---- Tasks and the service ----

function Get-Task([string]$Name) { @(Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue) }

# The task that runs the agent, SYSTEM's. Anyone may make a task of any name for themselves.
function Get-AgentTask {
    Get-Task $agentTask | Where-Object {
        'Interactive', 'Password', 'InteractiveOrPassword', 'S4U', 'Group' -notcontains "$($_.Principal.LogonType)"
    } | Select-Object -First 1
}

# Whether that task runs the program by its own name and not a copy, as setup.ps1 has it where the service
# can't be made. The program is all such a guest has to go back to, should the new one not work, so
# handover.ps1 gives the new one its place once it does.
function Test-RunsMain($Task) {
    $main = [regex]::Escape((Join-Path $programs $mainProgram)) + '(["''\s]|$)'
    [bool](@($Task.Actions) | Where-Object { "$($_.Execute) $($_.Arguments)" -match $main })
}

function Get-ServiceFacts([string]$Name) {
    Get-CimInstance -ClassName Win32_Service -Filter "Name='$Name'"
}

# The program in a service's command line.
function Get-ServiceProgram($Service) {
    if ("$($Service.PathName)" -match '^\s*"([^"]+)"') { return $Matches[1] }
    if ("$($Service.PathName)" -match '^\s*(.+?\.exe)(\s|$)') { return $Matches[1] }
    ''
}

function Remove-Trial {
    if (-not (Get-ServiceFacts $trialName)) { return }
    Stop-Service -Name $trialName -Force -NoWait -ErrorAction SilentlyContinue
    [void](Wait-Until 10 { (Get-ServiceFacts $trialName).State -ne 'Stop Pending' })
    [void](Invoke-Native 'sc.exe' @('delete', $trialName))
}

# Makes the agent's service. With the older task there it starts only by hand until the hand-over: a
# start of Windows in between must not bring two agents.
function New-AgentService([string]$Program, [bool]$ByHand) {
    $service = @{
        Name           = $serviceName
        DisplayName    = 'Guesthouse agent'
        Description    = 'Runs what Guesthouse on the host asks of this Windows. It only listens to the host this machine runs on.'
        BinaryPathName = '"{0}" "{1}"' -f $Program, $data
        StartupType    = $(if ($ByHand) { 'Manual' } else { 'Automatic' })
    }
    New-Service @service | Out-Null
    # Started again 5, 10 and 30 seconds after it fails, counted anew each day.
    [void](Invoke-Native 'sc.exe' @('failure', $serviceName, 'reset=', '86400', 'actions=', 'restart/5000/restart/10000/restart/30000'))
}

# ---- What the program does in place of older parts ----

# The helper Windows starts for whoever signs in. One that runs is asked to end, and the agent's service
# starts the new one.
function Set-SessionHelper([string]$Copy) {
    $wanted = '"{0}"' -f $Copy
    $before = Get-RegistryValue $runKey 'GuesthouseSession'
    if ($before -ne $wanted) {
        Set-RegistryValue $runKey 'GuesthouseSession' $wanted
        $notes.Add('the session helper is new')
        if ($before) {
            try {
                & {
                    . (Join-Path $programs 'session.ps1')
                    Send-SessionRequest 'quit'
                } | Out-Null
            } catch { }
            [void](Wait-Until 5 {
                    -not (Get-Process -Name 'guesthouse-session-*' -ErrorAction SilentlyContinue | Where-Object { $_.Path -ne $Copy })
                })
        }
    }
    Remove-OtherCopies 'session' $Copy
}

# The task guesthouse-display had the driver's display take over at a size written into its action.
# console.ps1 does that now and reads the size from take-over.txt, so it is kept there before the task
# goes. A file that is there already is newer than the task.
function Save-TakeOverSize($Task) {
    $file = Join-Path $data 'take-over.txt'
    if (Test-Path -LiteralPath $file) { return }
    $size = '1920 1080 60'
    foreach ($action in @($Task.Actions)) {
        if ("$($action.Execute) $($action.Arguments)" -match 'take-over-display\.ps1["'']*\s+([0-9]+)\s+([0-9]+)\s+([0-9]+)') {
            $size = $Matches[1], $Matches[2], $Matches[3] -join ' '
            break
        }
    }
    # A cut off write must not leave half a size under the name that is kept.
    $part = Get-PartName $file
    Write-Flushed $part ([Text.Encoding]::ASCII.GetBytes("$size`r`n"))
    Move-IntoPlace $part $file
}

function Remove-ReplacedTasks {
    foreach ($name in $replacedTasks) {
        foreach ($task in Get-Task $name) {
            if ($name -eq 'guesthouse-display') { Save-TakeOverSize $task }
            if ("$($task.State)" -eq 'Running') { Stop-ScheduledTask -InputObject $task -ErrorAction SilentlyContinue }
            Unregister-ScheduledTask -InputObject $task -Confirm:$false
            $notes.Add("took away the task $name")
        }
    }
}

# The viewer's helpers from when they were scripts, which hold the ports of the ones in the program.
# The same test as helper_script in guest/windows/tray/src/parse.rs. What a session's helper of now
# runs is left alone.
function Get-ScriptHelpers {
    $sessions = @(Get-CimInstance -ClassName Win32_Process -Filter "Name LIKE 'guesthouse-session-%'" | ForEach-Object { $_.ProcessId })
    @(Get-CimInstance -ClassName Win32_Process -Filter "Name='powershell.exe'" | Where-Object {
            "$($_.CommandLine)" -match '[\\/](Guesthouse|gpupv)[\\/](clipboard|files|window-size|app-windows)\.ps1("|''|\s|$)' -and
            $sessions -notcontains $_.ParentProcessId
        })
}

function Stop-ScriptHelpers {
    $found = Get-ScriptHelpers
    if ($found.Count -eq 0) { return }
    foreach ($process in $found) { Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue }
    [void](Wait-Until 5 { @(Get-ScriptHelpers).Count -eq 0 })
    $left = @(Get-ScriptHelpers).Count
    if ($found.Count -gt $left) { $notes.Add("ended $($found.Count - $left) helper(s) from before") }
    if ($left -gt 0) { $notes.Add("$left from before did not end") }
}

function Set-WindowApp {
    $app = Join-Path $programs $windowApp
    if (-not (Test-Path -LiteralPath $app -PathType Leaf)) { return }
    $wanted = '"{0}" --tray' -f $app
    if ((Get-RegistryValue $runKey 'GuesthouseApp') -eq $wanted) { return }
    Set-RegistryValue $runKey 'GuesthouseApp' $wanted
    $notes.Add('the window app starts at sign-in')
}

# The entry in Settings > Apps. Once Guesthouse Tools' setup is in the folder the entry is the setup's,
# as windows/setup's engine.rs writes it, with values of its own beside these.
function Set-Entry {
    if (-not (Test-Path -LiteralPath $entryKey)) { New-Item -Path $entryKey -Force | Out-Null }
    $setup = Join-Path $programs 'uninstall.exe'
    if (Test-Path -LiteralPath $setup -PathType Leaf) {
        $values = [ordered]@{
            DisplayName          = 'Guesthouse Tools'
            Publisher            = 'RUXN LLC'
            UninstallString      = '"{0}" --uninstall' -f $setup
            QuietUninstallString = '"{0}" --uninstall --silent' -f $setup
            DisplayIcon          = "$setup,0"
        }
    } else {
        $remove = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File "{0}"' -f (Join-Path $programs 'uninstall.ps1')
        $values = [ordered]@{
            DisplayName          = 'Guesthouse guest tools'
            Publisher            = 'Guesthouse'
            UninstallString      = $remove
            QuietUninstallString = "$remove -Quiet"
        }
    }
    $values['InstallLocation'] = $programs
    foreach ($name in $values.Keys) { Set-RegistryValue $entryKey $name $values[$name] }
    foreach ($name in 'NoModify', 'NoRepair') { Set-RegistryValue $entryKey $name 1 'DWord' }
    # Last, as a guest that names this version is taken to have the rest.
    if ($version) { Set-RegistryValue $entryKey 'DisplayVersion' "$version" }
}

# ---- The folder from before 0.18 ----

# Whether this guest still lives in the old folder: no token anywhere else, or the agent runs from
# there. In any other guest such a folder isn't Guesthouse's: anyone may make one at the top of the
# drive, and what is in it must not get in among the programs SYSTEM runs.
function Test-LivesInOld {
    if (-not $old -or -not (Test-Path -LiteralPath $old -PathType Container)) { return $false }
    if (-not (Test-HasToken $data)) { return $true }
    foreach ($action in @((Get-AgentTask).Actions)) {
        if ("$($action.Execute) $($action.Arguments)" -match ([regex]::Escape($old) + '[\\/]')) { return $true }
    }
    $false
}

function Test-HasToken([string]$Folder) {
    $file = Join-Path $Folder 'token.txt'
    (Test-Path -LiteralPath $file -PathType Leaf) -and [IO.File]::ReadAllText($file).Trim().Length -gt 0
}

# The token, first of all, and never where another account could read it for a moment: the new file
# is empty until it has its rules.
function Copy-Token {
    if ((Test-HasToken $data) -or -not (Test-HasToken $old)) { return 0 }
    $path = Join-Path $data 'token.txt'
    $part = Join-Path $data 'token.txt.new'
    [void](Remove-File $part)
    try {
        Write-Flushed $part ([byte[]]@()) 'CreateNew'
        $locked = Invoke-Native 'icacls.exe' @($part, '/inheritance:r', '/grant:r', '*S-1-5-18:F', '*S-1-5-32-544:F')
        if ($locked.Code -ne 0) { throw "the token's rules could not be set: $($locked.Said)" }
        Write-Flushed $part ([IO.File]::ReadAllBytes((Join-Path $old 'token.txt'))) 'Open'
        # An empty one there may be anyone's to read, so it goes, and its rules with it.
        [void](Remove-File $path)
        [IO.File]::Move($part, $path)
    } finally { [void](Remove-File $part) }
    1
}

# Where a path inside the old folder is now.
function Get-NewPlace([string]$Relative) {
    $isProgram = $Relative -match '^idd[\\/]' -or $Relative -match '^[^\\/]+\.(ps1|cs|dll|exe)$'
    Join-Path $(if ($isProgram) { $programs } else { $data }) $Relative
}

# The files in a folder, by their path inside it, and none that a link leads to.
function Get-FilesInside([string]$Folder, [string]$Before = '') {
    foreach ($item in @(Get-ChildItem -LiteralPath $Folder -Force)) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
        $relative = $Before + $item.Name
        if ($item -is [IO.DirectoryInfo]) { Get-FilesInside $item.FullName ($relative + [IO.Path]::DirectorySeparatorChar) } else { $relative }
    }
}

# Copies, as the older agent runs from there until the hand-over. A file the new folder has stays, but an
# empty one, as a power cut left some, is filled and keeps its rules. The keys are new at each start.
function Copy-OldFiles {
    $copied = 0
    foreach ($relative in @(Get-FilesInside $old)) {
        if ($relative -match '^token\.txt' -or $relative -match '^keys[\\/]') { continue }
        $path = Get-NewPlace $relative
        $there = New-Object System.IO.FileInfo $path
        if ($there.Exists -and $there.Length -gt 0) { continue }
        $source = Join-Path $old $relative
        if ($there.Exists -and (New-Object System.IO.FileInfo $source).Length -eq 0) { continue }
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $path))
        $part = Get-PartName $path
        try {
            Invoke-Patiently {
                # The older agent may have it open.
                $from = [IO.File]::Open($source, 'Open', 'Read', 'ReadWrite, Delete')
                try {
                    $to = [IO.File]::Open($part, 'Create', 'Write', 'None')
                    try { $from.CopyTo($to); $to.Flush($true) } finally { $to.Dispose() }
                } finally { $from.Dispose() }
                Move-IntoPlace $part $path
            }
        } finally { [void](Remove-File $part) }
        $copied++
    }
    $copied
}

# A command line with its paths in the old folder replaced, or nothing when one of them can't be. The new
# folder has a space in its name. A path in quotes keeps them, a bare one gets them, and a bare one
# inside double quotes, as in a -Command, has no safe way to get any.
function Get-MovedArguments([string]$Arguments) {
    $inOld = '(?i)' + [regex]::Escape($old) + '(?<rest>[\\/]?)'
    $moved = ''
    $at = 0
    while ($true) {
        $found = (New-Object regex $inOld).Match($Arguments, $at)
        if (-not $found.Success) { return $moved + $Arguments.Substring($at) }
        $after = $found.Index + $found.Length
        $next = if ($after -lt $Arguments.Length) { $Arguments[$after] } else { ' ' }
        if ($found.Groups['rest'].Length -eq 0) {
            # Another folder whose name starts the same is no business of ours. The old folder itself is
            # two folders now.
            if ("$next" -notmatch '["''\s;,)]') {
                $moved += $Arguments.Substring($at, $after - $at)
                $at = $after
                continue
            }
            return $null
        }
        $before = $Arguments.Substring(0, $found.Index)
        $quote = if ($before -match '["'']$') { $before.Substring($before.Length - 1) } else { '' }
        $path = ''
        if ($quote) {
            $end = $Arguments.IndexOf($quote, $after)
            if ($end -lt 0) { return $null }
            # An escaped quote ends in a backslash of its own.
            $path = $Arguments.Substring($after, $end - $after).TrimEnd('\')
            # Quotes around more than the path, as around a whole command.
            if ($path -match '\s' -and -not (Test-Path -LiteralPath (Join-Path $old $path))) { return $null }
            $new = Get-NewPlace $path
        } else {
            $path = [regex]::Match($Arguments.Substring($after), '^[^\s"'';,)|&]*').Value
            $new = Get-NewPlace $path
            $isInside = ([regex]::Matches($before, '"').Count % 2) -eq 1
            if ($isInside -and $new -match '\s') { return $null }
            if (-not $isInside) { $new = '"{0}"' -f $new }
        }
        if (-not $path) { return $null }
        $moved += $Arguments.Substring($at, $found.Index - $at) + $new
        $at = $after + $path.Length
    }
}

# Every other task that runs something in the old folder runs it in the new one.
function Move-Tasks {
    $inOld = '(?i)' + [regex]::Escape($old) + '([\\/"''\s]|$)'
    foreach ($task in @(Get-ScheduledTask)) {
        if ($agentTask, $handoverTask -contains $task.TaskName) { continue }
        if (-not (@($task.Actions) | Where-Object { "$($_.Arguments)" -match $inOld })) { continue }
        $canMove = $true
        foreach ($action in @($task.Actions)) {
            if ("$($action.Arguments)" -notmatch $inOld) { continue }
            $arguments = Get-MovedArguments $action.Arguments
            if ($null -eq $arguments) { $canMove = $false; break }
            $action.Arguments = $arguments
        }
        try {
            if (-not $canMove) { throw 'its path has no safe place for the new one' }
            Set-ScheduledTask -TaskName $task.TaskName -TaskPath $task.TaskPath -Action $task.Actions | Out-Null
            $notes.Add("moved the task $($task.TaskName)")
        } catch { $notes.Add("the task $($task.TaskName) still runs from $old") }
    }
}

# ---- The whole of it ----

# Starts handover.ps1 in a task of its own, as it ends the agent that this script runs in. The line in
# the log comes first: a hand-over that dies without a word leaves it as the last, which tells the host.
function Start-Handover([string]$AgentCopy) {
    $time = (Get-Date).ToString('yyyy-MM-ddTHH:mm:ss', [Globalization.CultureInfo]::InvariantCulture)
    [IO.File]::AppendAllText((Join-Path $data 'handover.log'), "$time handing over`r`n")
    $words = '-NoProfile -ExecutionPolicy Bypass -File "{0}" -Data "{1}" -Old "{2}" -Program "{3}"' -f
        (Join-Path $programs 'handover.ps1'), $data, $old, $AgentCopy
    $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $words
    $principal = New-ScheduledTaskPrincipal -UserId 'S-1-5-18' -LogonType ServiceAccount -RunLevel Highest
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 10)
    Register-ScheduledTask -TaskName $handoverTask -Action $action -Principal $principal -Settings $settings -Force | Out-Null
    Start-ScheduledTask -TaskName $handoverTask
}

# Does it all and gives the answer's first words.
function Update-Guest {
    $installed = "$(Get-RegistryValue $entryKey 'DisplayVersion')"
    if ($version -and (Test-LaterBuild $installed "$version")) { return "tools newer $installed" }

    foreach ($folder in $programs, $data) { [void][IO.Directory]::CreateDirectory($folder) }
    if (Test-LivesInOld) {
        $copied = (Copy-Token) + (Copy-OldFiles)
        if ($copied -gt 0) { $notes.Add("moved $copied from $old") }
        Move-Tasks
    }
    Clear-Leftovers
    $older = Get-AgentTask
    $leaveMain = Test-RunsMain $older
    $newProgram = Install-Files $installed $leaveMain
    Update-Refreshed

    $running = Get-Task $handoverTask
    if ($running | Where-Object { 'Running', 'Queued' -contains "$($_.State)" }) { return 'handover running' }
    foreach ($task in $running) { Unregister-ScheduledTask -InputObject $task -Confirm:$false }
    Remove-Trial

    # Both copies before anything else changes, so that one that can't be written leaves all as it was.
    if (-not $files -or -not $files.ContainsKey($mainProgram)) { throw "no $mainProgram to run the service with" }
    $bytes = $files[$mainProgram]
    if (-not ($newProgram -and $leaveMain)) { $bytes = [IO.File]::ReadAllBytes((Join-Path $programs $mainProgram)) }
    $agentCopy = Install-Copy 'agent' $bytes
    $sessionCopy = Install-Copy 'session' $bytes

    $service = Get-ServiceFacts $serviceName
    if (-not $service) { New-AgentService $agentCopy ([bool]$older) }
    $settled = -not $older -and (-not $service -or (Get-ServiceProgram $service) -eq $agentCopy)

    if ($settled) {
        # The setup run by hand may find one that was left to start by hand, or not at all.
        if ($service -and $service.StartMode -ne 'Auto') { Set-Service -Name $serviceName -StartupType Automatic }
        # The older agent, which the older service falls back to.
        $script = Join-Path $programs 'agent.ps1'
        if (Test-Path -LiteralPath $script) {
            if (Remove-File $script) { $notes.Add('took away agent.ps1') } else { $notes.Add('agent.ps1 is still there') }
        }
        Remove-OtherCopies 'agent' $agentCopy
        Set-SessionHelper $sessionCopy
        Remove-ReplacedTasks
        Stop-ScriptHelpers
    }
    Set-WindowApp
    Set-Entry
    if ($settled -and $old -and (Test-Path -LiteralPath $old)) {
        if (Remove-Folder $old) { $notes.Add("took away $old") } else { $notes.Add("$old is still there") }
    }

    if (-not $settled) {
        Start-Handover $agentCopy
        return 'handing over'
    }
    if (-not $service) { return 'tools installed' }
    if ($newProgram) { return 'agent updated' }
    'tools current'
}

# The one line of the answer. The process at its end must not be cut in two, so notes that don't fit are
# only counted.
function Get-Answer([string]$Words) {
    $end = " (agent $PID)"
    for ($said = $notes.Count; $said -ge 0; $said--) {
        $parts = @($Words) + @($notes.GetRange(0, $said))
        if ($said -lt $notes.Count) { $parts += "$($notes.Count - $said) more" }
        $line = (($parts -join '; ') -replace '\s+', ' ') + $end
        if ($line.Length -le $longestAnswer) { break }
    }
    $line
}

try { $words = @(Update-Guest)[-1] } catch { $words = "FAILED: $($_.Exception.Message)" }
Get-Answer $words
