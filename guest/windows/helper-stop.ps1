# Stops one of the viewer's helpers in the user's session. Sent by the host through the agent, for a
# stop alone or before helper-start.ps1, which goes on with $helperName and $helperDeadline. The host
# sets above this:
#   $helperName     clipboard, files, window-size or app-windows
#   $helperSeconds  how long it waits for all of it
# It says nothing: the host reads what helper-start.ps1 says last.
. (Join-Path $env:ProgramFiles 'Guesthouse\session.ps1')
$helperDeadline = New-HelperDeadline $helperSeconds
if ($helperName -eq 'app-windows') {
    # This one has changed how the user's windows look, and puts them back when it finds this file. It
    # can't delete the file itself, as it runs as the user.
    $helperQuit = Join-Path $env:ProgramData 'Guesthouse\app-windows.quit'
    Set-Content -LiteralPath $helperQuit -Value 'quit' -Encoding ASCII -ErrorAction SilentlyContinue
    Stop-ViewerHelper $helperName 2000 $helperDeadline | Out-Null
    Remove-Item -LiteralPath $helperQuit -Force -ErrorAction SilentlyContinue
} else {
    Stop-ViewerHelper $helperName 0 $helperDeadline | Out-Null
}
