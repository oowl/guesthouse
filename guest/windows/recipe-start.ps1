# Sent by the host through the agent, with $data, a recipe's steps as JSON, and $runner, recipe-run.ps1,
# set above it, both in Base64. Starts the steps in a task as the account that is signed in and says
# "started": they take longer than the agent waits, and winget is a program of the user's.
#
# The account writes only in its own profile, where this makes, deletes and allows nothing. What SYSTEM
# leaves for the steps is in folders that only SYSTEM and administrators can change.
& {
    . 'C:\Program Files\Guesthouse\session.ps1'
    $task = 'gpupv-recipe'
    $runnerFile = 'C:\Program Files\Guesthouse\recipe-run.ps1'
    $folder = 'C:\ProgramData\Guesthouse\recipe'
    $workFile = Join-Path $folder 'work.txt'

    $account = Get-SessionUser
    if (-not $account) { 'nobody is logged in'; return }
    # By the account's number, as its profile's folder can have another name.
    $sid = try { ([Security.Principal.NTAccount]$account).Translate([Security.Principal.SecurityIdentifier]).Value } catch { $null }
    $profiles = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList'
    $profileFolder = if ($sid) {
        (Get-ItemProperty -LiteralPath "$profiles\$sid" -Name ProfileImagePath -ErrorAction SilentlyContinue).ProfileImagePath
    }
    if (-not $profileFolder) { "no profile folder for $account"; return }
    $work = Join-Path $profileFolder ('AppData\Local\Guesthouse\recipe\' + [guid]::NewGuid().ToString('N'))

    # An earlier run goes with all it started. The number it left can be another program's by now, so
    # only a process that runs the runner is ended.
    Stop-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
    $earlierWork = Get-Content -LiteralPath $workFile -TotalCount 1 -ErrorAction SilentlyContinue
    $earlier = if ($earlierWork) { Get-Content -LiteralPath (Join-Path $earlierWork 'run.pid') -TotalCount 1 -ErrorAction SilentlyContinue }
    if ("$earlier" -match '\A[0-9]{1,10}\z') {
        $running = Get-CimInstance Win32_Process -Filter "ProcessId = $earlier" -ErrorAction SilentlyContinue
        if ($running.CommandLine -like "*-File `"$runnerFile`"*") {
            # What a program writes to its error stream must not stop this.
            $ErrorActionPreference = 'Continue'
            & taskkill.exe /PID $earlier /T /F 2>$null | Out-Null
        }
    }

    $ErrorActionPreference = 'Stop'
    try {
        [void][IO.Directory]::CreateDirectory($folder)
        Remove-Item "$folder\*" -Recurse -Force
        [IO.File]::WriteAllBytes((Join-Path $folder 'data.json'), [Convert]::FromBase64String($data))
        [IO.File]::WriteAllBytes($runnerFile, [Convert]::FromBase64String($runner))
        # With UTF-8's mark, or the host's Get-Content would read an account's name in the local code page.
        [IO.File]::WriteAllText($workFile, "$work`r`n", (New-Object Text.UTF8Encoding($true)))

        # Under conhost with no window, as Windows Terminal shows one whatever PowerShell is told.
        $action = New-ScheduledTaskAction -Execute conhost.exe -Argument ('--headless powershell.exe -NoProfile -ExecutionPolicy Bypass -File "' + $runnerFile + '" -Work "' + $work + '"')
        $principal = New-ScheduledTaskPrincipal -UserId $account -LogonType Interactive -RunLevel Highest
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero)
        Register-ScheduledTask -TaskName $task -Action $action -Principal $principal -Settings $settings -Force | Out-Null
        Start-ScheduledTask -TaskName $task
        'started'
    } catch {
        "the steps' task could not be made: $($_.Exception.Message)"
    }
}
