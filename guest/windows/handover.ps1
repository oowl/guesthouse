# Has the service run the agent, in place of the gpupv-agent task of older guests or of an older
# program. guest-tools.ps1 starts this in the task guesthouse-handover, as SYSTEM, since it stops the
# agent that guest-tools.ps1 itself runs in. By hand it is the same, as an administrator:
#   powershell -ExecutionPolicy Bypass -File handover.ps1
#
# The host waits while that task is there, 243 seconds at most, and then reads the last line of
# handover.log: " handed over" at its end, or why not. So the line comes first and taking the task away is
# the last thing done, whatever happened.
#
# A new program only stays once its agent listens. Until then the one before is put back, and at any
# moment exactly one of the two, the task or the service, starts an agent when Windows starts.
#
# Windows PowerShell 5.1 runs this. Only ASCII, and nothing newer than 5.1.
[Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSReviewUnusedParameter', '', Justification = 'The functions use them.')]
param(
    [string]$Data = (Join-Path $env:ProgramData 'Guesthouse'),
    # Where guests before 0.18 had everything. It goes once the service has taken over the agent. Empty in a
    # Windows that also starts the PC, which keeps such a folder.
    [string]$Old = 'C:\gpupv',
    # Empty leaves the service the program it has.
    [string]$Program = '',
    [int]$AgentPort = 8765,
    # The time the request that started this still needs to get its answer to the host.
    [int]$AnswerSeconds = 3,
    [int]$UpSeconds = 90
)
$ErrorActionPreference = 'Stop'
$serviceName = 'GuesthouseAgent'
$trialName = 'GuesthouseAgentTrial'
$agentTask = 'gpupv-agent'
$ownTask = 'guesthouse-handover'
$mainProgram = 'guesthouse-guest.exe'
# A service that doesn't stop by then is ended.
$stopSeconds = 10

# One line in the log. It must stay one, as the host reads the last, and it is never a reason to fail.
function Write-Log([string]$Words) {
    $time = (Get-Date).ToString('yyyy-MM-ddTHH:mm:ss', [Globalization.CultureInfo]::InvariantCulture)
    $line = "$time $(($Words -replace '\s+', ' ').Trim())`r`n"
    for ($try = 0; $try -lt 10; $try++) {
        try { [IO.File]::AppendAllText((Join-Path $Data 'handover.log'), $line); return } catch { Start-Sleep -Milliseconds 100 }
    }
}

# Waits until the check says true. Whether it did in time, by a clock that nobody can set.
function Wait-Until([int]$Seconds, [scriptblock]$Check) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while (-not (& $Check)) {
        $left = $Seconds * 1000 - $clock.ElapsedMilliseconds
        if ($left -le 0) { return $false }
        Start-Sleep -Milliseconds ([Math]::Min(1000, $left))
    }
    $true
}

# ---- Services ----

function Get-ServiceFacts([string]$Name) {
    Get-CimInstance -ClassName Win32_Service -Filter "Name='$Name'"
}

function Get-ServiceProgram($Service) {
    if ("$($Service.PathName)" -match '^\s*"([^"]+)"') { return $Matches[1] }
    if ("$($Service.PathName)" -match '^\s*(.+?\.exe)(\s|$)') { return $Matches[1] }
    ''
}

# Stops a service, and ends its process when it won't stop: Stop-Service alone would wait for ever.
function Stop-Fully([string]$Name) {
    $service = Get-ServiceFacts $Name
    if (-not $service -or $service.State -eq 'Stopped') { return }
    Stop-Service -Name $Name -Force -NoWait -ErrorAction SilentlyContinue
    if (Wait-Until $stopSeconds { (Get-ServiceFacts $Name).State -eq 'Stopped' }) { return }
    $process = (Get-ServiceFacts $Name).ProcessId
    if ($process) { Stop-Process -Id $process -Force -ErrorAction SilentlyContinue }
    if (-not (Wait-Until 5 { (Get-ServiceFacts $Name).State -eq 'Stopped' })) { throw "the service $Name did not stop" }
}

# Changes the service's command line. Through WMI, as 5.1 can't give sc.exe a word with quotes in it.
function Set-CommandLine([string]$Line) {
    $changed = Invoke-CimMethod -InputObject (Get-ServiceFacts $serviceName) -MethodName Change -Arguments @{ PathName = $Line }
    if ($changed.ReturnValue -ne 0) { throw "Windows did not take the service's program ($($changed.ReturnValue))" }
}

function Get-CommandLine([string]$ForProgram) { '"{0}" "{1}"' -f $ForProgram, $Data }

function Remove-Trial {
    if (-not (Get-ServiceFacts $trialName)) { return }
    Stop-Fully $trialName
    & {
        # 5.1 makes errors of what a program writes to its error stream.
        $ErrorActionPreference = 'Continue'
        & 'sc.exe' delete $trialName 2>&1 | Out-Null
    }
    [void](Wait-Until 5 { -not (Get-ServiceFacts $trialName) })
}

# Whether the agent of this very service listens: the process on the port is the service's child. That the
# service runs says nothing, and the one listening may be the agent from before.
function Test-AgentUp([string]$Name) {
    $service = Get-ServiceFacts $Name
    if (-not $service -or -not $service.ProcessId) { return $false }
    $listening = @(Get-NetTCPConnection -LocalPort $AgentPort -State Listen -ErrorAction SilentlyContinue)
    foreach ($owner in @($listening | ForEach-Object { $_.OwningProcess } | Select-Object -Unique)) {
        $process = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId=$owner"
        if ($process -and $process.ParentProcessId -eq $service.ProcessId) { return $true }
    }
    $false
}

function Start-Proven([string]$Name) {
    Start-Service -Name $Name
    if (-not (Wait-Until $UpSeconds { Test-AgentUp $Name })) {
        throw "the new program's agent did not listen within $UpSeconds s"
    }
}

# ---- The task from before the service ----

# SYSTEM's task that runs the agent. Anyone may make a task of any name for themselves.
function Get-AgentTask {
    @(Get-ScheduledTask -TaskName $agentTask -ErrorAction SilentlyContinue) | Where-Object {
        'Interactive', 'Password', 'InteractiveOrPassword', 'S4U', 'Group' -notcontains "$($_.Principal.LogonType)"
    } | Select-Object -First 1
}

# The path of the agent that a task runs: the program itself, what Get-Guard starts, or a script.
function Get-TaskAgent($Task) {
    foreach ($action in @($Task.Actions)) {
        $executed = "$($action.Execute)".Trim().Trim('"', "'")
        if ($executed -and (Test-IsProgram $executed)) { return $executed }
        $arguments = "$($action.Arguments)"
        # The guard first, as its command may have -File in it.
        if ($arguments -match '&\s+''((?:[^'']|'''')+)''') { return $Matches[1].Replace("''", "'") }
        if ($arguments -match '(?:^|\s)-File\s+(?:"([^"]+)"|''([^'']+)''|([^\s"'']+))') {
            return "$($Matches[1])$($Matches[2])$($Matches[3])"
        }
    }
    throw "it can't be told what the task $agentTask runs"
}

function Test-IsProgram([string]$Agent) { (Split-Path -Leaf $Agent) -eq $mainProgram }

# The task's action while both are there: it leaves the agent to the service once Windows starts that
# by itself, and runs its own until then. PowerShell only waits for a program with no console when it
# reads what the program says.
function Get-Guard([string]$Agent) {
    $run = "& '{0}'" -f $Agent.Replace("'", "''")
    if (Test-IsProgram $Agent) { $run += ' agent | Out-Null' }
    $check = "if ((Get-Service -Name $serviceName -ErrorAction SilentlyContinue).StartType -eq 'Automatic') { exit }"
    '-NoProfile -ExecutionPolicy Bypass -Command "{0}; {1}"' -f $check, $run
}

# Stops the task and ends what still runs its agent. The program runs as other things too, which stay,
# so of its processes only those started as the agent go.
function Stop-TaskAgent([string]$Agent) {
    try { Stop-ScheduledTask -TaskName $agentTask -ErrorAction SilentlyContinue } catch { }
    $wanted = [regex]::Escape($Agent)
    if (Test-IsProgram $Agent) { $wanted += '["'']?\s+agent(?![^\s"''])' }
    foreach ($process in @(Get-CimInstance -ClassName Win32_Process -Filter "Name='powershell.exe' OR Name='$mainProgram'")) {
        if ($process.ProcessId -ne $PID -and "$($process.CommandLine)" -match $wanted) {
            Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue
        }
    }
    # Windows won't start a task again while it counts it as running, which a failed service would need.
    [void](Wait-Until 5 { -not (Test-TaskRuns) })
}

function Test-TaskRuns { "$((Get-AgentTask).State)" -eq 'Running' }

# Starts the task's agent and sees that it runs: Windows says nothing of a start it leaves out.
function Start-TaskAgent {
    for ($try = 0; $try -lt 5; $try++) {
        if (Test-TaskRuns) { return }
        Start-ScheduledTask -TaskName $agentTask
        if (Wait-Until 2 { Test-TaskRuns }) { return }
    }
    throw 'Windows does not keep it running'
}

# ---- Once the service has it ----

# Has the disk take the service's settings now. Windows writes its registry a while after it deletes files,
# and a power cut in between has left a service naming a program that was gone. A flush only does
# something for a key a value was set through, so the command line is set to what it is.
function Save-ServiceToDisk {
    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey("SYSTEM\CurrentControlSet\Services\$serviceName", $true)
    if (-not $key) { throw 'the service has no key in the registry' }
    try {
        $kind = $key.GetValueKind('ImagePath')
        $line = $key.GetValue('ImagePath', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $key.SetValue('ImagePath', $line, $kind)
        $key.Flush()
    } finally { $key.Dispose() }
}

# Deletes a folder and what is in it, as much as can be, and takes a link away without going through it.
function Remove-Folder([string]$Path) {
    foreach ($item in @(Get-ChildItem -LiteralPath $Path -Force -ErrorAction SilentlyContinue)) {
        $isLink = $item.Attributes -band [IO.FileAttributes]::ReparsePoint
        try {
            if ($item -is [IO.DirectoryInfo]) {
                if ($isLink) { [IO.Directory]::Delete($item.FullName) } else { Remove-Folder $item.FullName }
            } else {
                if (-not $isLink -and $item.IsReadOnly) { $item.IsReadOnly = $false }
                [IO.File]::Delete($item.FullName)
            }
        } catch { }
    }
    try { [IO.Directory]::Delete($Path) } catch { }
}

# Gives the program its place where the task ran the older one by that name, which guest-tools.ps1 left
# there. Should this be cut off, the next start's guest-tools.ps1 writes it.
function Install-MainProgram([string]$Path) {
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash -eq (Get-FileHash -Algorithm SHA256 -LiteralPath $Program).Hash) { return }
    $part = Join-Path (Split-Path -Parent $Path) "part-$mainProgram"
    [IO.File]::Copy($Program, $part, $true)
    $stream = [IO.File]::Open($part, 'Open', 'ReadWrite', 'None')
    try { $stream.Flush($true) } finally { $stream.Dispose() }
    # What still runs from it can't be written over but can be renamed.
    $aside = '{0}.old-{1}' -f $Path, [DateTime]::UtcNow.Ticks
    [IO.File]::Move($Path, $aside)
    try { [IO.File]::Move($part, $Path) } catch {
        [IO.File]::Move($aside, $Path)
        throw
    }
}

# Takes away what ran the agent before. When the service's settings may not be on the disk yet all of it stays,
# for the next start's guest-tools.ps1. What is in use stays for that too.
function Remove-Before([string]$TaskAgent) {
    try { Save-ServiceToDisk } catch {
        Write-Log "the service's settings may not be on the disk yet, so what was before stays: $($_.Exception.Message)"
        return
    }
    if ($TaskAgent) {
        try {
            Unregister-ScheduledTask -TaskName $agentTask -Confirm:$false
            $isBeside = (Split-Path -Parent $TaskAgent) -eq (Split-Path -Parent $Program)
            if ($isBeside -and (Test-IsProgram $TaskAgent)) { Install-MainProgram $TaskAgent }
        } catch { Write-Log "what ran the agent before is not all gone: $($_.Exception.Message)" }
    }
    try {
        $current = Get-ServiceProgram (Get-ServiceFacts $serviceName)
        if ($current) {
            foreach ($file in @(Get-ChildItem -LiteralPath (Split-Path -Parent $current) -File -Force -Filter 'guesthouse-agent*')) {
                if ($file.FullName -ne $current) { try { [IO.File]::Delete($file.FullName) } catch { } }
            }
        }
    } catch { }
    if ($Old -and (Test-Path -LiteralPath $Old -PathType Container)) { Remove-Folder $Old }
}

# ---- The two ways ----

function Move-FromTask($Task) {
    # Without these nothing is touched: the task is all this guest has.
    try {
        if (-not (Get-ServiceFacts $serviceName)) { throw "there is no service $serviceName" }
        $agent = Get-TaskAgent $Task
    } catch {
        Write-Log "FAILED: $($_.Exception.Message); the task runs the agent"
        return
    }
    try {
        $action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument (Get-Guard $agent)
        Set-ScheduledTask -TaskName $agentTask -Action $action | Out-Null
        # By hand first: with the guard there, a start of Windows would leave the agent to a service that starts by itself.
        Set-Service -Name $serviceName -StartupType Manual
        Stop-Fully $serviceName
        Set-CommandLine (Get-CommandLine $Program)
        Stop-TaskAgent $agent
        Start-Proven $serviceName
        Set-Service -Name $serviceName -StartupType Automatic
    } catch {
        $words = "FAILED: $($_.Exception.Message); the task runs the agent"
        try { Stop-Fully $serviceName } catch { }
        try { Set-Service -Name $serviceName -StartupType Disabled } catch { }
        try { Start-TaskAgent } catch { $words += "; the task did not start: $($_.Exception.Message)" }
        Write-Log $words
        return
    }
    Remove-Before $agent
    Write-Log 'handed over'
}

function Move-FromProgram($Service) {
    $before = $Service.PathName
    $changed = $false
    try {
        Remove-Trial
        # It still starts with Windows, with the program it has.
        Stop-Fully $serviceName
        New-Service -Name $trialName -DisplayName 'Guesthouse agent, a new program on trial' -BinaryPathName (Get-CommandLine $Program) -StartupType Manual | Out-Null
        Start-Proven $trialName
        Remove-Trial
        $changed = $true
        Set-CommandLine (Get-CommandLine $Program)
        Start-Proven $serviceName
    } catch {
        $words = "FAILED: $($_.Exception.Message); the service runs the program it had"
        try { Remove-Trial } catch { }
        if ($changed) {
            try { Stop-Fully $serviceName } catch { }
            try { Set-CommandLine $before } catch { $words += "; its program could not be put back: $($_.Exception.Message)" }
        }
        # Whatever else failed, the guest needs an agent.
        for ($try = 1; $try -le 3; $try++) {
            try { Start-Service -Name $serviceName; break } catch {
                if ($try -eq 3) { $words += "; the service did not start: $($_.Exception.Message)" } else { Start-Sleep -Seconds 1 }
            }
        }
        Write-Log $words
        return
    }
    Remove-Before ''
    Write-Log 'handed over'
}

try {
    Start-Sleep -Seconds $AnswerSeconds
    $task = Get-AgentTask
    $service = Get-ServiceFacts $serviceName
    if (-not $Program) { $Program = Get-ServiceProgram $service }
    if ($task) {
        Move-FromTask $task
    } elseif ($service -and $Program -ne (Get-ServiceProgram $service)) {
        Move-FromProgram $service
    }
} catch {
    Write-Log "FAILED: $($_.Exception.Message)"
} finally {
    # The very last, as the host waits for it.
    for ($try = 0; $try -lt 5; $try++) {
        try {
            if (Get-ScheduledTask -TaskName $ownTask -ErrorAction SilentlyContinue) {
                Unregister-ScheduledTask -TaskName $ownTask -Confirm:$false
            }
            break
        } catch { Start-Sleep -Seconds 1 }
    }
}
