# The work for the session at Windows' console, which the service has that session's helper run, as its
# user, each time a session comes there. The display driver's display takes over first, at the size its
# install left, as setmode.ps1 leaves the screen alone where that display is.
$programs = Join-Path $env:ProgramFiles 'Guesthouse'
$takeOver = Join-Path (Join-Path $programs 'idd') 'take-over-display.ps1'
$sizeFile = Join-Path (Join-Path $env:ProgramData 'Guesthouse') 'take-over.txt'
$setMode = Join-Path $programs 'setmode.ps1'

$size = "$(Get-Content -LiteralPath $sizeFile -TotalCount 1 -ErrorAction SilentlyContinue)"
if ($size -match '\A\s*([0-9]{1,5}) ([0-9]{1,5}) ([0-9]{1,5})\s*\z' -and (Test-Path -LiteralPath $takeOver -PathType Leaf)) {
    & $takeOver ([int]$Matches[1]) ([int]$Matches[2]) ([int]$Matches[3])
}
if (Test-Path -LiteralPath $setMode -PathType Leaf) {
    "setmode: $(@(& $setMode) -join '; ')"
}
