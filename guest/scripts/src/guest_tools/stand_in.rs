//! The Windows that stands in for a guest's when its scripts run here: PowerShell functions with the
//! names of Windows' commands, over services, tasks, processes and a registry kept in memory. Files are
//! real ones, in the test's own folder. Parameters no command has, and questions this doesn't know, are
//! errors, so a script can't ask for something Windows wouldn't understand and pass.
//!
//! What a program does goes by its content: one with `broken` in it runs and never listens, any other
//! works. A file that starts with `signed` is signed.
//!
//! Every change of Windows goes through `Change`, which writes it down. A test can have the power cut
//! right before any of them, and is then told what the next start of Windows would find.

/// Services, tasks, processes and the registry.
pub const WINDOWS: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$global:did = New-Object System.Collections.Generic.List[string]
$global:changes = 0
$global:cutAt = 0
$global:services = [ordered]@{}
$global:onDisk = [ordered]@{}
$global:tasks = [ordered]@{}
$global:registry = @{}
$global:processes = New-Object System.Collections.ArrayList
$global:nextProcess = 10000001
$agentPort = 8765

function Say([string]$Line) { [Console]::Out.WriteLine($Line) }
function Leaf([string]$Path) { ($Path -split '[\\/]')[-1] }
function Change([string]$What) {
    $global:changes++
    if ($global:changes -eq $global:cutAt) {
        Say "cut before: $What"
        Show-NextStart 'as Windows had it' $global:services
        Show-NextStart 'as the disk had it' $global:onDisk
        [Console]::Out.Flush()
        [Environment]::Exit(0)
    }
    $global:did.Add($What)
}

# ---- Processes ----
function New-Process([string]$Path, [string]$CommandLine, [int]$Parent) {
    $process = [pscustomobject]@{
        ProcessId = $global:nextProcess++; ParentProcessId = $Parent; Name = (Leaf $Path)
        ExecutablePath = $Path; CommandLine = $CommandLine; Listens = $false
    }
    [void]$global:processes.Add($process)
    $process
}
function End-Process([int]$Id) {
    foreach ($process in @($global:processes | Where-Object { $_.ProcessId -eq $Id })) {
        $global:processes.Remove($process)
        foreach ($service in @($global:services.Values | Where-Object { $_.ProcessId -eq $Id })) {
            $service.Status = 'Stopped'
            $service.ProcessId = 0
            # The service's job ends its agent.
            foreach ($child in @($global:processes | Where-Object { $_.ParentProcessId -eq $Id })) { End-Process $child.ProcessId }
        }
    }
    foreach ($task in @($global:tasks.Values | Where-Object { $_.ProcessId -eq $Id })) { $task.ProcessId = 0; $task.State = 'Ready' }
}
function Listen($Process, [string]$Program) {
    if ([IO.File]::ReadAllText($Program) -match 'broken') { return }
    if (-not ($global:processes | Where-Object { $_.Listens })) { $Process.Listens = $true }
}
function Get-Process {
    [CmdletBinding()] param([string[]]$Name, [int[]]$Id)
    $found = @($global:processes | Where-Object {
            $process = $_
            if ($Id) { $Id -contains $process.ProcessId } else { @($Name | Where-Object { ($process.Name -replace '\.exe$', '') -like $_ }).Count -gt 0 }
        })
    if ($found.Count -eq 0) { Write-Error "no process $Name $Id" }
    $found | ForEach-Object { [pscustomobject]@{ Id = $_.ProcessId; ProcessName = ($_.Name -replace '\.exe$', ''); Path = $_.ExecutablePath } }
}
function Stop-Process {
    [CmdletBinding()] param([int]$Id, [switch]$Force)
    $process = $global:processes | Where-Object { $_.ProcessId -eq $Id }
    if (-not $process) { Write-Error "no process $Id"; return }
    Change "ended $($process.Name)"
    End-Process $Id
}
function Get-NetTCPConnection {
    [CmdletBinding()] param([int]$LocalPort, [string]$State)
    if ($LocalPort -ne $agentPort -or $State -ne 'Listen') { throw "a port nobody asks for: $LocalPort $State" }
    $found = @($global:processes | Where-Object { $_.Listens })
    if ($found.Count -eq 0) { Write-Error 'nobody listens' }
    $found | ForEach-Object { [pscustomobject]@{ OwningProcess = $_.ProcessId } }
}

# ---- Services ----
function Add-Service([string]$Name, [string]$Line, [string]$StartType) {
    $global:services[$Name] = [pscustomobject]@{ Name = $Name; PathName = $Line; StartType = $StartType; Status = 'Stopped'; ProcessId = 0; Deleted = $false }
}
function Need-Service([string]$Name) {
    $service = $global:services[$Name]
    if (-not $service) { throw "there is no service $Name" }
    $service
}
function Get-ProgramOf($Service) { [regex]::Match($Service.PathName, '^"([^"]+)" "[^"]+"$').Groups[1].Value }
function Run-Service($Service) {
    $program = Get-ProgramOf $Service
    if (-not $program -or -not [IO.File]::Exists($program)) { throw "the service $($Service.Name) has no program to start: $($Service.PathName)" }
    $process = New-Process $program $Service.PathName 4
    $Service.Status = 'Running'
    $Service.ProcessId = $process.ProcessId
    if ([IO.File]::ReadAllText($program) -match 'broken') { return }
    $agent = Join-Path (Split-Path -Parent $program) 'guesthouse-guest.exe'
    Listen (New-Process $agent "`"$agent`" agent --restart-on-change" $process.ProcessId) $program
}
function Get-Service {
    [CmdletBinding()] param([string]$Name)
    $service = $global:services[$Name]
    if ($service) { $service.PSObject.Copy() } else { Write-Error "there is no service $Name" }
}
function New-Service {
    [CmdletBinding()] param([string]$Name, [string]$DisplayName, [string]$Description, [string]$BinaryPathName, [string]$StartupType)
    if ($global:services[$Name]) { throw "there is a service $Name" }
    if (-not $DisplayName) { throw "$Name has no name to show" }
    Change "made the service $Name, $StartupType"
    Add-Service $Name $BinaryPathName $StartupType
}
function Set-Service {
    [CmdletBinding()] param([string]$Name, [string]$StartupType)
    $service = Need-Service $Name
    Change "$Name starts $StartupType"
    $service.StartType = $StartupType
}
function Start-Service {
    [CmdletBinding()] param([string]$Name)
    $service = Need-Service $Name
    if ($service.Status -eq 'Running') { return }
    if ($service.StartType -eq 'Disabled') { throw "the service $Name is disabled" }
    Change "started the service $Name"
    Run-Service $service
}
function Stop-Service {
    [CmdletBinding()] param([string]$Name, [switch]$Force, [switch]$NoWait)
    $service = Need-Service $Name
    if ($service.Status -ne 'Running') { return }
    Change "stopped the service $Name"
    End-Process $service.ProcessId
}
function sc.exe {
    $global:LASTEXITCODE = 0
    if ($args[0] -eq 'failure' -and $args.Count -eq 6) { Change "$($args[1]) comes back: $($args[2..5] -join ' ')"; return }
    if ($args[0] -ne 'delete' -or $args.Count -ne 2) { throw "sc.exe doesn't know $args" }
    if ((Need-Service $args[1]).Status -eq 'Running') { throw "$($args[1]) still runs" }
    Change "deleted the service $($args[1])"
    $global:services.Remove($args[1])
}

# ---- WMI ----
function Test-Query($Object, [string]$Filter) {
    if (-not $Filter) { return $true }
    foreach ($part in $Filter -split ' OR ') {
        $query = [regex]::Match($part, "^(Name|ProcessId)(=| LIKE )'?([^']+)'?$")
        if (-not $query.Success) { throw "WMI doesn't know the question $Filter" }
        $wanted = $query.Groups[3].Value.Replace('%', '*')
        if ("$($Object.($query.Groups[1].Value))" -like $wanted) { return $true }
    }
    $false
}
function Get-CimInstance {
    [CmdletBinding()] param([string]$ClassName, [string]$Filter)
    if ($ClassName -eq 'Win32_Process') { return @($global:processes | Where-Object { Test-Query $_ $Filter } | ForEach-Object { $_.PSObject.Copy() }) }
    if ($ClassName -ne 'Win32_Service') { throw "WMI has no $ClassName here" }
    foreach ($service in @($global:services.Values | Where-Object { Test-Query $_ $Filter })) {
        [pscustomobject]@{
            Name = $service.Name; PathName = $service.PathName; ProcessId = $service.ProcessId; State = $service.Status
            StartMode = ($service.StartType -replace '^Automatic$', 'Auto')
        }
    }
}
function Invoke-CimMethod {
    [CmdletBinding()] param($InputObject, [string]$MethodName, [hashtable]$Arguments)
    if ($MethodName -ne 'Change' -or @($Arguments.Keys) -join ',' -ne 'PathName') { throw "WMI doesn't know $MethodName $($Arguments.Keys)" }
    $service = Need-Service $InputObject.Name
    $before = Leaf (Get-ProgramOf $service)
    Change "$($service.Name) runs $(Leaf (Get-ProgramOf ([pscustomobject]$Arguments))) in place of $before"
    $service.PathName = $Arguments.PathName
    [pscustomobject]@{ ReturnValue = 0 }
}

# ---- Tasks ----
function Add-Task([string]$Name, $Actions, [string]$LogonType = 'ServiceAccount') {
    $global:tasks[$Name] = [pscustomobject]@{
        TaskName = $Name; TaskPath = '\'; State = 'Ready'; ProcessId = 0; Actions = @($Actions)
        Principal = [pscustomobject]@{ UserId = 'SYSTEM'; LogonType = $LogonType }
    }
}
function Copy-Task($Task) {
    $copy = $Task.PSObject.Copy()
    $copy.Actions = @($Task.Actions | ForEach-Object { $_.PSObject.Copy() })
    $copy
}
function Find-Task([string]$TaskName, $InputObject) {
    if ($InputObject) { $TaskName = $InputObject.TaskName }
    $task = $global:tasks[$TaskName]
    if (-not $task) { throw "there is no task $TaskName" }
    $task
}
# What the task that ran the agent does when it starts: its own test of the service, and the agent.
function Get-TaskAgentToRun($Task, $Services) {
    $action = $Task.Actions[0]
    if ((Leaf $action.Execute) -eq 'guesthouse-guest.exe') { return $action.Execute }
    if ($action.Execute -ne 'powershell.exe') { throw "the task runs $($action.Execute)" }
    $guard = [regex]::Match($action.Arguments, "^-NoProfile -ExecutionPolicy Bypass -Command `"if \((?<check>.+?)\) \{ exit \}; & '(?<agent>[^']+)'(?<more> agent \| Out-Null)?`"$")
    if ($guard.Success) {
        if (((Leaf $guard.Groups['agent'].Value) -eq 'guesthouse-guest.exe') -ne $guard.Groups['more'].Success) { throw "the guard runs it wrong: $($action.Arguments)" }
        # The test itself runs, over these services.
        $now = $global:services
        $global:services = $Services
        try { if (Invoke-Expression $guard.Groups['check'].Value) { return $null } } finally { $global:services = $now }
        return $guard.Groups['agent'].Value
    }
    $script = [regex]::Match($action.Arguments, '-File (?:"([^"]+)"|(\S+))')
    if (-not $script.Success) { throw "the task runs nothing this knows: $($action.Arguments)" }
    $script.Groups[1].Value + $script.Groups[2].Value
}
function Run-AgentTask($Task) {
    $agent = Get-TaskAgentToRun $Task $global:services
    if (-not $agent) { return }
    if (-not [IO.File]::Exists($agent)) { throw "the task's agent is gone: $agent" }
    $action = $Task.Actions[0]
    $process = New-Process $action.Execute "$($action.Execute) $($action.Arguments)" 4
    $Task.State = 'Running'
    $Task.ProcessId = $process.ProcessId
    if ($action.Execute -eq 'powershell.exe' -and (Leaf $agent) -eq 'guesthouse-guest.exe') {
        $process = New-Process $agent "`"$agent`" agent" $process.ProcessId
    }
    Listen $process $agent
}
function Get-ScheduledTask {
    [CmdletBinding()] param([string]$TaskName)
    if (-not $TaskName) { return @($global:tasks.Values | ForEach-Object { Copy-Task $_ }) }
    if ($global:tasks[$TaskName]) { Copy-Task $global:tasks[$TaskName] } else { Write-Error "there is no task $TaskName" }
}
function New-ScheduledTaskAction {
    [CmdletBinding()] param([string]$Execute, [string]$Argument)
    [pscustomobject]@{ Execute = $Execute; Arguments = $Argument }
}
function New-ScheduledTaskPrincipal {
    [CmdletBinding()] param([string]$UserId, [string]$LogonType, [string]$RunLevel)
    [pscustomobject]@{ UserId = $UserId; LogonType = $LogonType; RunLevel = $RunLevel }
}
function New-ScheduledTaskSettingsSet {
    [CmdletBinding()] param([switch]$AllowStartIfOnBatteries, [switch]$DontStopIfGoingOnBatteries, [TimeSpan]$ExecutionTimeLimit)
    "batteries $AllowStartIfOnBatteries $DontStopIfGoingOnBatteries, $($ExecutionTimeLimit.TotalMinutes) minutes"
}
function Register-ScheduledTask {
    [CmdletBinding()] param([string]$TaskName, $Action, $Principal, $Settings, [switch]$Force)
    if ($global:tasks[$TaskName] -and -not $Force) { throw "there is a task $TaskName" }
    Change "made the task $TaskName for $($Principal.UserId) $($Principal.LogonType) $($Principal.RunLevel), $Settings"
    Add-Task $TaskName $Action
}
function Set-ScheduledTask {
    [CmdletBinding()] param([string]$TaskName, [string]$TaskPath, $Action)
    $task = Find-Task $TaskName
    Change "changed what the task $TaskName runs"
    $task.Actions = @($Action)
}
function Unregister-ScheduledTask {
    [CmdletBinding()] param([string]$TaskName, $InputObject, [switch]$Confirm)
    if (-not $PSBoundParameters.ContainsKey('Confirm') -or $Confirm) { throw 'this would ask somebody' }
    $task = Find-Task $TaskName $InputObject
    Change "took away the task $($task.TaskName)"
    $global:tasks.Remove($task.TaskName)
}
function Start-ScheduledTask {
    [CmdletBinding()] param([string]$TaskName, $InputObject)
    $task = Find-Task $TaskName $InputObject
    # As Windows does: another start of one that runs is left out, and nothing is said.
    if ($task.State -eq 'Running') { return }
    Change "started the task $($task.TaskName)"
    # The hand-over is the test's to run, as a step of its own.
    if ($task.TaskName -eq 'gpupv-agent') { Run-AgentTask $task } else { $task.State = 'Running' }
}
function Stop-ScheduledTask {
    [CmdletBinding()] param([string]$TaskName, $InputObject)
    $task = Find-Task $TaskName $InputObject
    if ($task.State -ne 'Running') { return }
    Change "stopped the task $($task.TaskName)"
    $task.State = 'Ready'
    if ($task.ProcessId) { End-Process $task.ProcessId }
}

# ---- The registry, and the commands that also do files ----
function Test-IsKept([string]$Path) { $Path -match '^(HKLM:|Registry::|Cert:)' }
function Add-Key([string]$Key) { if (-not $global:registry.ContainsKey($Key)) { $global:registry[$Key] = [ordered]@{} } }
function Name-Value([string]$Key, [string]$Name) {
    if ($Key -like '*\Uninstall\GuesthouseGuestTools') { "entry $Name" } elseif ($Key -like '*\CurrentVersion\Run') { "sign-in $Name" } else { "$Key $Name" }
}
function Get-ItemProperty {
    [CmdletBinding()] param([string]$LiteralPath, [string]$Name)
    $values = $global:registry[$LiteralPath]
    if (-not $values -or ($Name -and -not $values.Contains($Name))) { Write-Error "no $LiteralPath $Name"; return }
    [pscustomobject]$values
}
function New-ItemProperty {
    [CmdletBinding()] param([string]$LiteralPath, [string]$Name, $Value, [string]$PropertyType, [switch]$Force)
    if (-not $global:registry.ContainsKey($LiteralPath)) { throw "there is no key $LiteralPath" }
    if (-not $Force) { throw "$Name may be there already" }
    if (($Value -is [int]) -ne ($PropertyType -eq 'DWord')) { throw "$Name is no $PropertyType" }
    Change "$(Name-Value $LiteralPath $Name)=$Value"
    $global:registry[$LiteralPath][$Name] = $Value
}
function Remove-ItemProperty {
    [CmdletBinding()] param([string]$LiteralPath, [string]$Name)
    if (-not $global:registry[$LiteralPath] -or -not $global:registry[$LiteralPath].Contains($Name)) { throw "no $LiteralPath $Name" }
    Change "took away $(Name-Value $LiteralPath $Name)"
    $global:registry[$LiteralPath].Remove($Name)
}
function New-Item {
    [CmdletBinding()] param([string]$Path, [switch]$Force)
    if (-not (Test-IsKept $Path)) { throw "scripts make folders through .NET: $Path" }
    if ($global:registry.ContainsKey($Path)) { throw "this would empty $Path" }
    Change "made the key $(Leaf $Path)"
    Add-Key $Path
}
function Test-Path {
    [CmdletBinding()] param([Parameter(Position = 0)][string]$Path, [string]$LiteralPath, [string]$PathType)
    if (Test-IsKept $LiteralPath) { return [bool]($global:registry.Keys | Where-Object { $_ -eq $LiteralPath -or $_.StartsWith("$LiteralPath\") }) }
    Microsoft.PowerShell.Management\Test-Path @PSBoundParameters
}
function Remove-Item {
    [CmdletBinding()] param([string]$Path, [string]$LiteralPath, [switch]$Recurse, [switch]$Force, [switch]$DeleteKey)
    $wanted = "$Path$LiteralPath"
    if (-not (Test-IsKept $wanted)) { Microsoft.PowerShell.Management\Remove-Item @PSBoundParameters; return }
    $keys = @($global:registry.Keys | Where-Object { $_ -eq $wanted -or $_.StartsWith("$wanted\") })
    if ($keys.Count -eq 0) { throw "there is no $wanted" }
    if ($keys.Count -gt 1 -and -not $Recurse) { throw "this would ask somebody about $wanted" }
    Change "took away $wanted$(if ($DeleteKey) { ' and its key' })"
    foreach ($key in $keys) { $global:registry.Remove($key) }
}
function Get-ChildItem {
    [CmdletBinding()] param([Parameter(Position = 0)][string]$Path, [string]$LiteralPath, [string]$Filter, [switch]$Force, [switch]$File, [switch]$Directory)
    $wanted = "$Path$LiteralPath"
    if (-not (Test-IsKept $wanted)) { return Microsoft.PowerShell.Management\Get-ChildItem @PSBoundParameters }
    $names = @($global:registry.Keys | Where-Object { $_.StartsWith("$wanted\") } | ForEach-Object { $_.Substring($wanted.Length + 1).Split('\')[0] } | Sort-Object -Unique)
    foreach ($name in $names) {
        $values = $global:registry["$wanted\$name"]
        [pscustomobject]@{ PSChildName = $name; Thumbprint = $name; Subject = "$(if ($values) { $values['Subject'] })" }
    }
}

# ---- What else the scripts ask ----
function Get-AuthenticodeSignature {
    [CmdletBinding()] param([string]$LiteralPath)
    if ($LiteralPath -notlike '*.exe') { throw "Windows may not know how to read $LiteralPath" }
    [pscustomobject]@{ Status = $(if ([IO.File]::ReadAllText($LiteralPath).StartsWith('signed')) { 'Valid' } else { 'NotSigned' }) }
}
function icacls.exe {
    $global:LASTEXITCODE = 0
    Change "rules of $(Leaf $args[0]) with $((New-Object IO.FileInfo $args[0]).Length) bytes in it: $($args[1..9] -join ' ')"
}
# .NET's own registry can't be stood in for, so the test puts this in its place in the text.
$global:localMachine = [pscustomobject]@{} | Add-Member -PassThru ScriptMethod OpenSubKey {
    param($Path, $Writable)
    if ($Path -notmatch '^SYSTEM\\CurrentControlSet\\Services\\(\w+)$' -or -not $Writable) { throw "no key $Path to write to" }
    $service = Need-Service $Matches[1]
    [pscustomobject]@{ Service = $service; WasSet = $false } |
        Add-Member -PassThru ScriptMethod GetValue { param($Name, $Default, $Options) if ($Name -ne 'ImagePath' -or "$Options" -ne 'DoNotExpandEnvironmentNames') { throw "$Name $Options" }; $this.Service.PathName } |
        Add-Member -PassThru ScriptMethod GetValueKind { param($Name) 'ExpandString' } |
        Add-Member -PassThru ScriptMethod SetValue { param($Name, $Value, $Kind) if ("$Kind" -ne 'ExpandString') { throw "ImagePath became $Kind" }; $this.Service.PathName = $Value; $this.WasSet = $true } |
        Add-Member -PassThru ScriptMethod Dispose { } |
        Add-Member -PassThru ScriptMethod Flush {
            # As with Windows' own, a flush through a key that wrote nothing does nothing.
            if (-not $this.WasSet) { return }
            $program = Get-ProgramOf $this.Service
            $copies = @([IO.Directory]::GetFiles((Split-Path -Parent $program), 'guesthouse-agent*') | ForEach-Object { Leaf $_ } | Sort-Object)
            Change "flushed with $($this.Service.Name) running $(Leaf $program) and there: $($copies -join ' ')"
            Save-Registry
        }
}
function Save-Registry {
    $global:onDisk = [ordered]@{}
    foreach ($service in $global:services.Values) { $global:onDisk[$service.Name] = $service.PSObject.Copy() }
}
"#;

/// A guest as a test describes it, a start and a hand-over as the host has them run, and how each
/// leaves the guest, a fact a line.
pub const STORY: &str = r#"
function Test-Works([string]$Program) {
    if (-not [IO.File]::Exists($Program)) { 'GONE' } elseif ([IO.File]::ReadAllText($Program) -match 'broken') { 'BROKEN' } else { 'works' }
}
function Show-NextStart([string]$How, $Services) {
    $starts = @()
    foreach ($service in $Services.Values) {
        if ($service.StartType -ne 'Automatic') { continue }
        $starts += "$($service.Name) $(Test-Works (Get-ProgramOf $service))"
    }
    $task = $global:tasks['gpupv-agent']
    if ($task) {
        $agent = Get-TaskAgentToRun $task $Services
        if ($agent) { $starts += "gpupv-agent $(Test-Works $agent)" }
    }
    Say "next start $($How): $($starts -join ', ')"
}

function Show-Guest {
    foreach ($line in $global:did) { Say "did $line" }
    foreach ($folder in $programs, $data, $old) {
        if (-not [IO.Directory]::Exists($folder)) { continue }
        foreach ($file in @([IO.Directory]::GetFiles($folder, '*', 'AllDirectories') | Sort-Object)) {
            Say "file $((Leaf (Split-Path -Parent $folder)))/$($file.Substring($folder.Length + 1).Replace('\', '/'))"
        }
    }
    foreach ($service in $global:services.Values) {
        Say "service $($service.Name) $(Leaf (Get-ProgramOf $service)) $($service.StartType) $($service.Status)"
    }
    foreach ($task in $global:tasks.Values) {
        Say "task $($task.TaskName) $($task.State): $($task.Actions[0].Execute) $($task.Actions[0].Arguments)"
    }
    foreach ($process in $global:processes) { Say "process $($process.CommandLine)" }
    foreach ($process in @($global:processes | Where-Object { $_.Listens })) {
        $service = @($global:services.Values | Where-Object { $_.ProcessId -eq $process.ParentProcessId })
        Say "agent of $(if ($service) { "$($service[0].Name) $(Leaf (Get-ProgramOf $service[0]))" } else { 'gpupv-agent' })"
    }
    foreach ($name in 'GuesthouseSession', 'GuesthouseApp') {
        if ($global:registry[$runKey] -and $global:registry[$runKey].Contains($name)) { Say "sign-in $name=$($global:registry[$runKey][$name])" }
    }
}

function Start-Step([string]$Name) {
    $global:did.Clear()
    # Windows writes its registry to the disk some seconds after a change.
    Save-Registry
    Say "== $Name"
}

$runKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
$entryKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools'
$programs = Join-Path $env:ProgramFiles 'Guesthouse'
$data = Join-Path $env:ProgramData 'Guesthouse'

# The guest the story starts with: its service with the agent copy that is in the folder, or the task
# that runs the agent, and the helper of the session.
function Set-Guest([bool]$HasService, [string]$EntryVersion, [string]$TaskRuns, [string]$TaskArguments) {
    Add-Key $runKey
    if ($EntryVersion) {
        Add-Key $entryKey
        $global:registry[$entryKey]['DisplayVersion'] = $EntryVersion
    }
    if ($HasService) {
        $copy = @([IO.Directory]::GetFiles($programs, 'guesthouse-agent-*.exe') | Sort-Object)[0]
        Add-Service 'GuesthouseAgent' "`"$copy`" `"$data`"" 'Automatic'
        Run-Service $global:services['GuesthouseAgent']
        $helper = @([IO.Directory]::GetFiles($programs, 'guesthouse-session-*.exe') | Sort-Object)[0]
        $global:registry[$runKey]['GuesthouseSession'] = "`"$helper`""
        [void](New-Process $helper "`"$helper`"" 4)
    }
    if ($TaskRuns) {
        Add-Task 'gpupv-agent' ([pscustomobject]@{ Execute = $TaskRuns; Arguments = $TaskArguments })
        Run-AgentTask $global:tasks['gpupv-agent']
    }
}

# As the agent runs what the host sends.
function Invoke-AgentRequest([string]$AgentScript) {
    $ErrorActionPreference = 'Continue'
    try { Invoke-Expression $AgentScript 2>&1 | Out-String -Width 220 } catch { "ERROR: $_" }
}
function Invoke-Start([string]$Script) {
    Start-Step 'start'
    $said = (Invoke-AgentRequest $Script).Trim() -replace '\r?\n', '<new line>'
    Say "said $said"
    Show-Guest
}

# By the arguments the task was given, so that the two scripts are held to agree on them.
function Invoke-Handover {
    Start-Step 'hand-over'
    $action = (Find-Task 'guesthouse-handover').Actions[0]
    $words = [regex]::Match($action.Arguments, '^-NoProfile -ExecutionPolicy Bypass -File "(?<file>[^"]+)"(?: -(?<name>\w+) "(?<value>[^"]*)")+$')
    if ($action.Execute -ne 'powershell.exe' -or -not $words.Success) { throw "the task runs $($action.Execute) $($action.Arguments)" }
    $parameters = @{ AnswerSeconds = 0; UpSeconds = 1 }
    for ($at = 0; $at -lt $words.Groups['name'].Captures.Count; $at++) {
        $parameters[$words.Groups['name'].Captures[$at].Value] = $words.Groups['value'].Captures[$at].Value
    }
    $text = [IO.File]::ReadAllText($words.Groups['file'].Value)
    $inPlace = $text.Replace('[Microsoft.Win32.Registry]::LocalMachine', '$global:localMachine')
    if ($inPlace -eq $text) { throw 'the hand-over opens the registry some other way now' }
    $wrote = @(& ([scriptblock]::Create($inPlace)) @parameters 2>&1)
    if ($wrote.Count -gt 0) { throw "the hand-over wrote $wrote" }
    $log = Join-Path $data 'handover.log'
    Say "said $(@([IO.File]::ReadAllLines($log))[-1])"
    Show-Guest
}

# As Settings > Apps runs the one in the folder, with places of the test's own for what isn't in the
# folders the environment names.
function Invoke-Uninstall([hashtable]$More) {
    Start-Step 'uninstall'
    $said = @(& (Join-Path $programs 'uninstall.ps1') -DataFolders $data, $old -PeopleFolder $people -InfFolder $infs @More 2>&1)
    foreach ($line in $said) { Say "said $line" }
    Show-Guest
}

function Invoke-Restart {
    Start-Step 'restart'
    $global:processes.Clear()
    foreach ($task in $global:tasks.Values) { $task.State = 'Ready'; $task.ProcessId = 0 }
    foreach ($service in $global:services.Values) { $service.Status = 'Stopped'; $service.ProcessId = 0 }
    foreach ($service in @($global:services.Values | Where-Object { $_.StartType -eq 'Automatic' })) { Run-Service $service }
    if ($global:tasks['gpupv-agent']) { Run-AgentTask $global:tasks['gpupv-agent'] }
    Show-Guest
}
"#;
