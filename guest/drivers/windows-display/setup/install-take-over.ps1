# Leaves the size the display driver's display takes over the desktop at: install-take-over.ps1 WIDTH
# HEIGHT HZ, as SYSTEM or an administrator, after the driver's install. Guesthouse's console.ps1 has the
# display take over at that size each time a session comes to Windows' console. Older guests did it with
# a task of its own, which goes.
param([Parameter(Mandatory)][int]$Width, [Parameter(Mandatory)][int]$Height, [Parameter(Mandatory)][int]$Hz)
$folder = Join-Path $env:ProgramData 'Guesthouse'
[void][IO.Directory]::CreateDirectory($folder)
Set-Content -LiteralPath (Join-Path $folder 'take-over.txt') -Value "$Width $Height $Hz" -Encoding Ascii -ErrorAction Stop
Unregister-ScheduledTask -TaskName 'guesthouse-display' -Confirm:$false -ErrorAction SilentlyContinue
"The driver's display takes over at ${Width}x$Height, $Hz Hz, each time a session comes to the console."
