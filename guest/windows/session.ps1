# The agent's scripts reach a user's desktop through here. The agent is SYSTEM in a session that has no
# desktop, so guesthouse-guest.exe asks the service, and the service has the helper in the user's session
# do the work (guest/windows/app/src/in_session.rs).
#
# Dot-sourced from C:\Program Files\Guesthouse by text the host sends, by older hosts too, so the names,
# the parameters and what comes back stay as they are. Loading it only defines things.
$GuesthouseSessionProgram = [IO.Path]::Combine($env:ProgramFiles, 'Guesthouse', 'guesthouse-guest.exe')
$GuesthouseHelperKeys = [IO.Path]::Combine($env:ProgramData, 'Guesthouse', 'keys')

# Asks the program and gives back Text, all it wrote, or Trouble, why it couldn't be asked. It has no
# window, and PowerShell wouldn't wait for such a program, so .NET starts it. It keeps its own time limits.
function Invoke-GuesthouseProgram([string]$Words, [string]$InputText = '') {
    $answer = [pscustomobject]@{ Text = ''; Trouble = '' }
    if (-not [IO.File]::Exists($GuesthouseSessionProgram)) {
        $answer.Trouble = 'guesthouse-guest.exe is missing, which the next start of the VM puts back'
        return $answer
    }
    # .NET Framework puts the console's encoding's mark, where it has one, before all input.
    try {
        if ([Console]::InputEncoding.GetPreamble().Length) { [Console]::InputEncoding = New-Object Text.UTF8Encoding($false) }
    } catch { }
    $asked = New-Object Diagnostics.Process
    try {
        $how = $asked.StartInfo
        $how.FileName = $GuesthouseSessionProgram
        $how.Arguments = "in-session $Words"
        $how.UseShellExecute = $false
        $how.CreateNoWindow = $true
        $how.RedirectStandardInput = $true
        $how.RedirectStandardOutput = $true
        $how.RedirectStandardError = $true
        $how.StandardOutputEncoding = [Text.Encoding]::UTF8
        [void]$asked.Start()
        # What it says of words it doesn't know is read and dropped: the exit code tells the same.
        $asked.BeginErrorReadLine()
        # One that has ended already takes no input, and its exit code says why.
        try {
            $bytes = [Text.Encoding]::UTF8.GetBytes($InputText)
            $asked.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
            $asked.StandardInput.BaseStream.Flush()
        } catch { }
        try { $asked.StandardInput.Close() } catch { }
        $answer.Text = $asked.StandardOutput.ReadToEnd()
        $asked.WaitForExit()
        if ($asked.ExitCode -ne 0) {
            $answer.Trouble = "guesthouse-guest.exe doesn't know this ($($asked.ExitCode)): update Guesthouse Tools"
        }
    } catch {
        $answer.Trouble = "guesthouse-guest.exe did not run: $($_.Exception.Message)"
    } finally {
        $asked.Dispose()
    }
    $answer
}

# Work in the session, as the object the hosts read: Ran, and then Session, User, Code and Output, or
# Nobody and Trouble. Every property is always there.
function Invoke-SessionWork([string]$Words, [string]$InputText) {
    $result = [pscustomobject]@{
        Ran = $false; Session = $null; User = ''; Code = $null; Output = ''; Nobody = $false; Trouble = ''
    }
    $answer = Invoke-GuesthouseProgram $Words $InputText
    if ($answer.Trouble) {
        $result.Trouble = $answer.Trouble
        return $result
    }
    # What the work wrote starts after the second line end and can have any number of its own.
    $parts = $answer.Text.Split([char[]]"`n", 3)
    if ($parts[0] -match '\Aran ([0-9]{1,9}) (-?[0-9]{1,10})\r?\z') {
        $result.Ran = $true
        $result.Session = [int]$Matches[1]
        $result.Code = [long]$Matches[2]
        if ($parts.Count -gt 1) { $result.User = $parts[1].TrimEnd("`r") }
        if ($parts.Count -gt 2) { $result.Output = $parts[2] }
        return $result
    }
    $result.Nobody = $parts[0].Trim() -eq 'nobody'
    $result.Trouble = if ($parts.Count -gt 1) { ($parts[1..($parts.Count - 1)] -join ' ').Trim() } else { '' }
    if (-not $result.Trouble) { $result.Trouble = 'guesthouse-guest.exe gave no answer' }
    $result
}

function Invoke-SessionScript([string]$File, [int]$Seconds = 30) {
    Invoke-SessionWork "script $Seconds" $File
}

function Invoke-SessionCommand([string]$Command, [int]$Seconds = 30) {
    Invoke-SessionWork "command $Seconds" $Command
}

# The account work in the session runs as, PC\name, or nothing.
function Get-SessionUser {
    try {
        $answer = Invoke-GuesthouseProgram 'user'
        $account = $answer.Text.Trim()
        if (-not $answer.Trouble -and $account) { $account }
    } catch { }
}

function Send-SessionRequest([string]$Request) {
    try { [void](Invoke-GuesthouseProgram $Request) } catch { }
}

# The time by which work has to be done when the host waits $Seconds for the answer: 5 seconds before it
# stops, so the answer gets there. In ticks of the Stopwatch, which a change of the PC's time leaves alone.
function New-HelperDeadline([int]$Seconds) {
    if ($Seconds -le 0) { $Seconds = 30 }
    [long]([Diagnostics.Stopwatch]::GetTimestamp() + ($Seconds - 5) * [Diagnostics.Stopwatch]::Frequency)
}

function Get-HelperLeft($Deadline) {
    $ticks = [long]$Deadline - [Diagnostics.Stopwatch]::GetTimestamp()
    if ($ticks -le 0) { return 0 }
    [int][Math]::Min([Math]::Floor($ticks * 1000.0 / [Diagnostics.Stopwatch]::Frequency), [int]::MaxValue)
}

function Stop-ViewerHelper([string]$Name, [int]$GraceMilliseconds = 0, $Deadline = (New-HelperDeadline 30)) {
    try { [void](Invoke-GuesthouseProgram "stop $Name $GraceMilliseconds $(Get-HelperLeft $Deadline)") } catch { }
}

# Says what the program says: the program makes the helper's key, and only with -Tell gives it back.
# Hosts of 0.18 and 0.19 pass -Sta, which has no use any more.
function Start-ViewerHelper {
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSReviewUnusedParameter', 'Sta')]
    param([string]$Name, [int]$Port, $Deadline = (New-HelperDeadline 30), [switch]$Sta, [switch]$Tell)
    try {
        $words = "start $Name $Port $(Get-HelperLeft $Deadline)"
        if ($Tell) { $words += ' tell' }
        $answer = Invoke-GuesthouseProgram $words
        if ($answer.Trouble) { "not started: $($answer.Trouble)" } else { $answer.Text.TrimEnd("`r", "`n") }
    } catch {
        "not started: $($_.Exception.Message)"
    }
}

# The key of the helper's last start, which only SYSTEM and administrators can read.
function Get-ViewerHelperKey([string]$Name) {
    try {
        $file = [IO.Path]::Combine($GuesthouseHelperKeys, "$Name.key")
        $key = "$([IO.File]::ReadAllLines($file) | Select-Object -First 1)".Trim()
        if ($key) { $key }
    } catch { }
}
