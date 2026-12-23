# Sent by the host through the agent, with $data, lean Windows' list as JSON, and $runner, lean.ps1, set
# above it, both in Base64. Removing packages takes longer than the agent waits, so a task of SYSTEM's
# does it, and the host reads its status.txt.
& {
    $task = 'gpupv-lean'
    $runnerFile = 'C:\Program Files\Guesthouse\lean.ps1'
    $folder = 'C:\ProgramData\Guesthouse\lean'
    $dataFile = Join-Path $folder 'data.json'
    $status = Join-Path $folder 'status.txt'
    Stop-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
    $ErrorActionPreference = 'Stop'
    try {
        [void][IO.Directory]::CreateDirectory($folder)
        Remove-Item "$folder\*" -Recurse -Force
        [IO.File]::WriteAllBytes($dataFile, [Convert]::FromBase64String($data))
        [IO.File]::WriteAllBytes($runnerFile, [Convert]::FromBase64String($runner))
        # Through conhost.exe --headless, so no console window comes up.
        $action = New-ScheduledTaskAction -Execute conhost.exe -Argument "--headless powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$runnerFile`" -Data `"$dataFile`" -Status `"$status`""
        $principal = New-ScheduledTaskPrincipal -UserId 'S-1-5-18' -LogonType ServiceAccount -RunLevel Highest
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 30)
        Register-ScheduledTask -TaskName $task -Action $action -Principal $principal -Settings $settings -Force | Out-Null
        Start-ScheduledTask -TaskName $task
        'started'
    } catch {
        "lean Windows' task could not be made: $($_.Exception.Message)"
    }
}
