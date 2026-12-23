# Sent by the host through the agent, with $request set above it: 'get', or the text for the guest's
# clipboard in Base64. Asks the clipboard's helper in the user's session and says "answer " and what it
# said. No answer at all says there is no helper. In a scope of its own, as an older guest's agent runs
# this among its own names.
& {
    . 'C:\Program Files\Guesthouse\session.ps1'
    . 'C:\Program Files\Guesthouse\helper-link.ps1'
    $key = Get-ViewerHelperKey 'clipboard'
    if (-not $key) { return }
    # The host waits 10 seconds.
    $helper = Connect-ViewerHelper 8766 $key 8000
    if (-not $helper) { return }
    try {
        if (Send-HelperText $helper "$request`n") {
            $said = Read-HelperRest $helper 4194304
            if ($null -ne $said) { "answer $said" }
        }
    } finally {
        $helper.Client.Dispose()
    }
}
