# take-over-display.ps1 WIDTH HEIGHT HZ makes the screen of the display driver the only one Windows
# uses. It has to run in the session at the console and as its user, as Windows lets nothing else change
# that session's displays. The work itself is in Guesthouse's program (guest/windows/app/src/take_over.rs).
# MONITOR\GHS0001 is the ID of that screen's monitor. Its name alone would not do, as another program's
# screen has the same one. Hosts search this file for the ID, and without it take the file for an old
# script of the same name.
param([int]$Width = 1920, [int]$Height = 1080, [int]$Hz = 60)
$program = Join-Path (Join-Path $env:ProgramFiles 'Guesthouse') 'guesthouse-guest.exe'
if (-not (Test-Path -LiteralPath $program -PathType Leaf)) {
    "$(Get-Date -Format s) guesthouse-guest.exe is missing, leaving the displays as they are"
    return
}
# What an older program writes to its error stream must not stop this. The program has no window, and
# Windows PowerShell waits for one and has its exit code only when its output goes on through a pipe.
$ErrorActionPreference = 'Continue'
$said = @(& $program take-over $Width $Height $Hz 2>$null | ForEach-Object { $_ })
if ($LASTEXITCODE -ne 0) {
    "$(Get-Date -Format s) guesthouse-guest.exe can't take over the displays ($LASTEXITCODE): update Guesthouse Tools"
    return
}
$said
