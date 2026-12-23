# The caller's end of a link to one of the viewer's helpers, which listen inside the guest on its
# loopback address. The other end is guest/windows/app/src/viewer.rs. Each side proves that it has the
# key from the helper's last start, and the key itself never goes over the link. So another program that
# got the port first neither learns the key nor can pass for the helper.
# Each line ends in LF, and a proof is HMAC-SHA256 under the key:
#   helper: HNONCE
#   caller: CNONCE and the proof of "caller HNONCE CNONCE"
#   helper: the proof of "helper CNONCE HNONCE"
# Only then the request goes out. Dot-sourced from C:\Program Files\Guesthouse by the ask scripts, which
# can be an older host's: Connect-ViewerHelper, Send-HelperText, Read-HelperRest and a link's Client
# stay as they are. Loading it only defines functions, and none of them throws.

function Close-HelperLink($Link) {
    try { $Link.Client.Close() } catch { }
}

# Waits for a network task within the time the whole link has, however slowly bytes come. The clock is a
# steady one. False when the time is up or the task failed.
function Wait-HelperTask($Link, $Task) {
    $left = $Link.Milliseconds - $Link.Clock.ElapsedMilliseconds
    if ($left -le 0) { return $false }
    try { $Task.Wait([int]$left) } catch { $false }
}

# The next bytes, at most as many as $Buffer takes: how many came, 0 at the end, and -1 for trouble.
function Read-HelperBytes($Link, [byte[]]$Buffer) {
    try {
        $reading = $Link.Stream.ReadAsync($Buffer, 0, $Buffer.Length)
        if (Wait-HelperTask $Link $reading) { return $reading.Result }
    } catch { }
    -1
}

# The next line of the handshake, without its end. Nothing when it is longer than 256 bytes or the link
# ends or fails first. What came after the line stays in Pending.
function Read-HelperLine($Link) {
    $buffer = New-Object byte[] 512
    while (($end = [Array]::IndexOf($Link.Pending, [byte]10)) -lt 0) {
        if ($Link.Pending.Length -gt 256) { return }
        $count = Read-HelperBytes $Link $buffer
        if ($count -le 0) { return }
        $joined = New-Object byte[] ($Link.Pending.Length + $count)
        [Array]::Copy($Link.Pending, 0, $joined, 0, $Link.Pending.Length)
        [Array]::Copy($buffer, 0, $joined, $Link.Pending.Length, $count)
        $Link.Pending = $joined
    }
    if ($end -gt 256) { return }
    $length = $end
    if ($length -gt 0 -and $Link.Pending[$length - 1] -eq 13) { $length-- }
    $line = [Text.Encoding]::UTF8.GetString($Link.Pending, 0, $length)
    $rest = New-Object byte[] ($Link.Pending.Length - $end - 1)
    [Array]::Copy($Link.Pending, $end + 1, $rest, 0, $rest.Length)
    $Link.Pending = $rest
    $line
}

function ConvertTo-HelperHex([byte[]]$Bytes) {
    [BitConverter]::ToString($Bytes).Replace('-', '').ToLowerInvariant()
}

# The key is used as the text it is, not as the bytes its digits stand for.
function Get-HelperProof([string]$Key, [string]$Text) {
    $mac = New-Object Security.Cryptography.HMACSHA256 -ArgumentList (, [Text.Encoding]::UTF8.GetBytes($Key))
    try { ConvertTo-HelperHex $mac.ComputeHash([Text.Encoding]::UTF8.GetBytes($Text)) } finally { $mac.Dispose() }
}

# Looks at every character whatever the first ones were, so the time says nothing of how much was right.
function Test-HelperProof([string]$Wanted, [string]$Given) {
    if ($Given.Length -ne $Wanted.Length) { return $false }
    $differs = 0
    for ($at = 0; $at -lt $Wanted.Length; $at++) {
        $differs = $differs -bor ([int]$Wanted[$at] -bxor [int]$Given[$at])
    }
    $differs -eq 0
}

# Gives a link once both sides have proved themselves, else nothing. $Milliseconds is for the whole
# link, from this call to its last byte, not only for connecting.
function Connect-ViewerHelper([int]$Port, [string]$Key, [int]$Milliseconds = 5000) {
    # With no key anyone could make the proofs.
    if (-not $Key) { return }
    $link = $null
    $shown = $false
    try {
        $link = [pscustomobject]@{
            Client       = New-Object Net.Sockets.TcpClient([Net.Sockets.AddressFamily]::InterNetwork)
            Stream       = $null
            Pending      = New-Object byte[] 0
            Clock        = [Diagnostics.Stopwatch]::StartNew()
            Milliseconds = $Milliseconds
        }
        if (-not (Wait-HelperTask $link $link.Client.ConnectAsync([Net.IPAddress]::Loopback, $Port))) { return }
        $link.Stream = $link.Client.GetStream()

        # As text, since -cnotmatch says nothing at all of a function's no answer.
        $theirs = "$(Read-HelperLine $link)"
        if ($theirs -cnotmatch '\A[0-9a-f]{32}\z') { return }
        $random = New-Object byte[] 16
        $source = [Security.Cryptography.RandomNumberGenerator]::Create()
        try { $source.GetBytes($random) } finally { $source.Dispose() }
        $ours = ConvertTo-HelperHex $random
        if (-not (Send-HelperText $link "$ours $(Get-HelperProof $Key "caller $theirs $ours")`n")) { return }
        $shown = Test-HelperProof (Get-HelperProof $Key "helper $ours $theirs") "$(Read-HelperLine $link)"
        if ($shown) { $link }
    } catch {
        $shown = $false
    } finally {
        if ($link -and -not $shown) { Close-HelperLink $link }
    }
}

# Says whether all of the text was written.
function Send-HelperText($Link, [string]$Text) {
    try {
        $bytes = [Text.Encoding]::UTF8.GetBytes($Text)
        if (Wait-HelperTask $Link $Link.Stream.WriteAsync($bytes, 0, $bytes.Length)) { return $true }
    } catch { }
    Close-HelperLink $Link
    $false
}

# Everything the helper still sends until it closes the link, as text. Nothing if that is over $Most
# bytes, comes too late, or the link breaks.
function Read-HelperRest($Link, [int]$Most) {
    try {
        $all = New-Object IO.MemoryStream
        $all.Write($Link.Pending, 0, $Link.Pending.Length)
        $Link.Pending = New-Object byte[] 0
        $buffer = New-Object byte[] 65536
        while ($all.Length -le $Most) {
            $count = Read-HelperBytes $Link $buffer
            if ($count -eq 0) { return [Text.Encoding]::UTF8.GetString($all.ToArray()) }
            if ($count -lt 0) { break }
            $all.Write($buffer, 0, $count)
        }
    } catch { }
    Close-HelperLink $Link
}
