# Sent by the host through the agent once the desktop is up, on a machine with a shared folder, with the
# folder's address in place of the mark. The agent is SYSTEM, and a drive belongs to one sign-in, so the
# user's session maps it. The host looks for "mapped" in what this says, leaving out every "not mapped",
# so nothing else here may say that word.
& {
    $address = '@SHARE_ADDRESS@'
    # Windows' WebDAV client refuses files over 50 MB until told otherwise. This is the most it takes,
    # and it reads the value only as it starts. A Windows that also starts the PC itself, which the host
    # says with $alsoStartsPc, keeps the limit it has.
    $settings = 'HKLM:\SYSTEM\CurrentControlSet\Services\WebClient\Parameters'
    $most = 'ffffffff'
    $limit = (Get-ItemProperty -LiteralPath $settings -Name FileSizeLimitInBytes -ErrorAction SilentlyContinue).FileSizeLimitInBytes
    if (-not $alsoStartsPc -and '{0:x8}' -f $limit -ne $most) {
        Set-ItemProperty -LiteralPath $settings -Name FileSizeLimitInBytes -Value ([Convert]::ToUInt32($most, 16)) -Type DWord -ErrorAction SilentlyContinue
        Stop-Service -Name WebClient -Force -ErrorAction SilentlyContinue -WarningAction SilentlyContinue
    }
    Start-Service -Name WebClient -ErrorAction SilentlyContinue -WarningAction SilentlyContinue

    . 'C:\Program Files\Guesthouse\session.ps1'
    # The address ends in the key the folder is served under, which shows a drive of ours.
    $key = $address.Trim('/').Split('/')[-1]
    $map = "if ((net.exe use | Out-String).Contains('$key')) { exit 0 }; net.exe use * '$address' /persistent:no; exit `$LASTEXITCODE"
    $done = Invoke-SessionCommand $map -Seconds 20
    if ($done.Nobody) {
        'nobody is logged in'
    } elseif (-not $done.Ran) {
        "not mapped: $($done.Trouble -replace 'mapped', 'connected')"
    } elseif ($done.Code -eq 0) {
        'mapped'
    } else {
        'not mapped'
    }
}
