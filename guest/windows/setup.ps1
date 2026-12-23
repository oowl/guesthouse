# SetupComplete.cmd runs this from the install disc, as SYSTEM, when Windows' own setup ends and before
# anyone signs in. It puts Guesthouse Tools in, and what only an install does. A step that fails is said
# and the next ones still run: the host looks at the finished guest with check.ps1. What this writes
# goes to setup-out.log.
$disc = $PSScriptRoot
$programs = 'C:\Program Files\Guesthouse'
$data = 'C:\ProgramData\Guesthouse'
$store = 'C:\Windows\System32\HostDriverStore\FileRepository'
# The host's driver files, by the disc's folder, and the store's folder where the daemon says they are.
$driverFolders = [ordered]@{
    nvidia = 'nv_dispi.inf_amd64_gpupv'
    amd = 'amdxc.inf_amd64_gpupv'
    intel = 'iigd_dch.inf_amd64_gpupv'
}

function Write-SetupLog([string]$Line) {
    $Line
    Add-Content -LiteralPath (Join-Path $data 'setup.log') -Value "$(Get-Date -Format s) $Line" -Encoding UTF8
}

function Step([string]$Name, [scriptblock]$Work) {
    "== $Name"
    try { & $Work } catch { Write-SetupLog "FAILED: ${Name}: $($_.Exception.Message)" }
}

function Test-OnDisc([string]$Name) { Test-Path -LiteralPath (Join-Path $disc $Name) }

# Files from the disc come with its read-only mark, which would stop the updates that write over them.
function Copy-FromDisc([string]$Name, [string]$Folder) {
    Copy-Item -LiteralPath (Join-Path $disc $Name) -Destination $Folder -Force -ErrorAction Stop
    (Get-Item -LiteralPath (Join-Path $Folder $Name) -Force).IsReadOnly = $false
}

function Copy-TreeFromDisc([string]$Name, [string]$Folder) {
    [void][IO.Directory]::CreateDirectory($Folder)
    Get-ChildItem -LiteralPath (Join-Path $disc $Name) -Force |
        Copy-Item -Destination $Folder -Recurse -Force -ErrorAction Stop
    Get-ChildItem -LiteralPath $Folder -Recurse -File -Force | Where-Object IsReadOnly | ForEach-Object { $_.IsReadOnly = $false }
}

# Runs Guesthouse Tools' setup, and gives why it didn't work, or nothing.
function Install-Tools {
    $name = 'guesthouse-tools-setup.exe'
    if (-not (Test-OnDisc $name)) { return "the disc has no $name" }
    $setup = Join-Path $disc $name
    # A build of one's own has no signature.
    $signature = Get-AuthenticodeSignature -LiteralPath $setup
    if ($signature.Status -ne 'Valid') {
        Write-SetupLog "$name is not validly signed ($($signature.Status)), and runs all the same" | Out-Host
    }
    # The setup reads this one, and leaves the display driver out.
    if (Test-OnDisc 'display-driver-off') { $env:GUESTHOUSE_DISPLAY_DRIVER = 'off' }
    try {
        # Through .NET, which keeps the process' handle and so its exit code however soon it ends, and
        # waits for the setup alone and not for what it leaves running.
        $how = New-Object Diagnostics.ProcessStartInfo
        $how.FileName = $setup
        $how.Arguments = '--silent --log "{0}"' -f (Join-Path $data 'tools-setup.log')
        $how.UseShellExecute = $false
        $run = [Diagnostics.Process]::Start($how)
        $run.WaitForExit()
        if (0, 3010 -notcontains $run.ExitCode) { "it ended with $($run.ExitCode), and tools-setup.log says why" }
    } catch {
        "it did not start: $($_.Exception.Message -replace '\s+', ' ')"
    } finally {
        Remove-Item -LiteralPath Env:GUESTHOUSE_DISPLAY_DRIVER -ErrorAction SilentlyContinue
    }
}

Step 'folders' {
    foreach ($folder in $programs, $data, (Join-Path $data 'cap')) { [void][IO.Directory]::CreateDirectory($folder) }
}
Step 'the token' { Copy-FromDisc 'token.txt' $data }
Step 'the screen''s script' { Copy-FromDisc 'setmode.ps1' $programs }

# guest-rights.ps1 uses a function of logon-secret.ps1's.
Step 'who may change them' {
    . (Join-Path $disc 'logon-secret.ps1')
    & (Join-Path $disc 'guest-rights.ps1')
}

# The host's end of QEMU's user network, and nobody on a network the guest is bridged to.
Step 'the agent''s port' {
    if (-not (Get-NetFirewallRule -DisplayName 'gpupv-agent' -ErrorAction SilentlyContinue)) {
        New-NetFirewallRule -DisplayName 'gpupv-agent' -Direction Inbound -Protocol TCP -LocalPort 8765 -RemoteAddress 10.0.2.2 -Action Allow -ErrorAction Stop | Out-Null
    }
}

# check.ps1 reads tools-setup.txt, and the host shows it.
$toolsFailure = try { Install-Tools } catch { "$($_.Exception.Message -replace '\s+', ' ')" }
$toolsResult = if ($toolsFailure) { "FAILED: Guesthouse Tools' setup: $toolsFailure" } else { "Guesthouse Tools' setup: done" }
Set-Content -LiteralPath (Join-Path $data 'tools-setup.txt') -Value $toolsResult -Encoding UTF8
Write-SetupLog $toolsResult

# With no tools the host still has to reach the guest. A later start puts the service in the task's place.
Step 'an agent without the tools' {
    if (Get-Service -Name 'GuesthouseAgent' -ErrorAction SilentlyContinue) { return }
    $program = Join-Path $programs 'guesthouse-guest.exe'
    if (-not (Test-Path -LiteralPath $program)) { Copy-FromDisc 'guesthouse-guest.exe' $programs }
    $action = New-ScheduledTaskAction -Execute $program -Argument 'agent'
    $trigger = New-ScheduledTaskTrigger -AtStartup
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero)
    Register-ScheduledTask -TaskName 'gpupv-agent' -Action $action -Trigger $trigger -Settings $settings -User 'SYSTEM' -RunLevel Highest -Force -ErrorAction Stop | Out-Null
}

Step 'no sleep' {
    & powercfg.exe /change standby-timeout-ac 0
    & powercfg.exe /change monitor-timeout-ac 0
    & powercfg.exe /hibernate off
}

# The firmware's largest mode, which the app picks by the VGA's memory.
Step 'the largest screen mode' { & bcdedit.exe /set '{current}' highestmode on }

foreach ($vendor in $driverFolders.Keys) {
    if (Test-OnDisc $vendor) {
        Step "the host's driver files: $vendor" { Copy-TreeFromDisc $vendor (Join-Path $store $driverFolders[$vendor]) }
    }
}

if (Test-OnDisc 'intel') {
    Step "Intel's files in Windows' folders" {
        $list = Join-Path (Join-Path $store $driverFolders['intel']) 'system-files.txt'
        if ((Test-Path -LiteralPath $list) -and (Test-OnDisc 'nv-files.ps1')) {
            & (Join-Path $disc 'nv-files.ps1') $list -StoreFolder $driverFolders['intel'] *>&1 |
                Out-File -FilePath (Join-Path $data 'system-files.log') -Encoding utf8
        }
    }
    # As far as known, this has Intel's Direct3D 12 driver use its classic module.
    Step "Intel's Direct3D 12 setting" {
        $key = 'HKLM:\SOFTWARE\INTEL\IGFX\D3D12'
        if (-not (Test-Path -LiteralPath $key)) { New-Item -Path $key -Force | Out-Null }
        Set-ItemProperty -LiteralPath $key -Name EnableTrinity -Value 2 -Type DWord -ErrorAction Stop
    }
}

# Only on the disc of a machine made with them.
foreach ($name in 'remote-desktop.ps1', 'ssh.ps1') {
    if (Test-OnDisc $name) {
        Step $name {
            & (Join-Path $disc $name) *>&1 | Out-File -FilePath (Join-Path $data 'remote-access.log') -Encoding utf8 -Append
        }
    }
}

if (Test-OnDisc 'windows-serial-driver\vioser.inf') {
    Step "virtio-win's driver for the agent's serial port" {
        $folder = Join-Path $data 'serial-driver'
        Copy-TreeFromDisc 'windows-serial-driver' $folder
        & pnputil.exe /add-driver (Join-Path $folder 'vioser.inf') /install | Out-File -FilePath (Join-Path $data 'serial-driver.log') -Encoding utf8
    }
}

# Last, as the host takes an agent that answers for a guest that is set up.
Step 'the agent' {
    if (Get-ScheduledTask -TaskName 'gpupv-agent' -ErrorAction SilentlyContinue) {
        Start-ScheduledTask -TaskName 'gpupv-agent' -ErrorAction Stop
    } else {
        Start-Service -Name 'GuesthouseAgent' -ErrorAction Stop
    }
}
Write-SetupLog 'setup done'
