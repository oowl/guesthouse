# SPDX-License-Identifier: GPL-2.0-or-later
#
# DRAFT. Not run in a guest yet: every line is unproven until it is.
#
# What the graphics driver's setup does in a Windows guest once its files are in place, and what
# its uninstaller undoes. Run by the setup program (windows/setup built with its `guest` feature),
# elevated, hidden, from the install folder; never by hand except to repair:
#   powershell -ExecutionPolicy Bypass -File setup.ps1 install
#   powershell -ExecutionPolicy Bypass -File setup.ps1 uninstall
# The install folder holds, beside this script: driver\ (the INF, its catalog and every file the
# INF names, ALREADY SIGNED; this signs nothing), GuesthouseResize.exe, and Kosmodrom\ with the
# panel, whose shortcut in Start is the setup program's to make.
# install:   refuses a package with a private key in it. A package that carries our public
#            certificate (driver\ruxn-driver.cer) is a test-signed one: the certificate is trusted
#            when it is for signing code and nothing else, and test signing is turned on. A
#            package without one is signed by Microsoft and needs neither. Then the driver goes to
#            Windows with pnputil, and the display helper is set to start at every sign-in.
# uninstall: removes the display helper's task and takes the driver out of Windows. The
#            certificate and test signing are left as they are: other drivers may need them.
# Both say how it went on the first serial port, in the words the Mac app waits for.
# Exit code 0, or 3010 when it worked but Windows has to restart first, or 1 with the reason as the
# last line of setup.log.
param([Parameter(Mandatory)][ValidateSet('install', 'uninstall')][string]$Verb)
$ErrorActionPreference = 'Stop'
$app = $PSScriptRoot
$driver = Join-Path $app 'driver'
$kosmbus = Join-Path $app 'kosmbus'
$log = Join-Path $app 'setup.log'
$inf = Join-Path $driver 'ruxnwddm-full.inf'
$catalog = 'ruxnwddm-full.cat'
$kosmbusCatalog = 'kosmbus.cat'
$kosmbusInfs = @('kosmbus.inf', 'kosminput.inf', 'kosmstream.inf', 'kosmnet.inf', 'kosmaudio.inf')
$kosmbusDrivers = @('kosmbus.sys', 'kosminput.sys', 'kosmstream.sys', 'kosmnet.sys', 'kosmaudio.sys')
$certificate = Join-Path $driver 'ruxn-driver.cer'
$resize = Join-Path $app 'GuesthouseResize.exe'
$task = 'Guesthouse Display Resize'
$restartNeeded = 3010
$alreadyExists = 259

# The setup program writes to the same file between this script's lines, so each line is written
# sharing the file and tried again if it's busy. A line that can't be written is lost: the log is
# never a reason to fail.
function Say([string]$line) {
    $bytes = [System.Text.Encoding]::UTF8.GetBytes("$(Get-Date -Format s) $line`r`n")
    for ($try = 0; $try -lt 20; $try++) {
        try {
            $file = [System.IO.File]::Open($log, [System.IO.FileMode]::Append, [System.IO.FileAccess]::Write, [System.IO.FileShare]::ReadWrite)
            try { $file.Write($bytes, 0, $bytes.Length) } finally { $file.Dispose() }
            return
        } catch { Start-Sleep -Milliseconds 50 }
    }
}

# What the Mac app waits for on the serial port (mac/host/src/install/windows.rs, `marker`).
function Tell-Host([string]$text) {
    try {
        $port = New-Object System.IO.Ports.SerialPort COM1, 115200
        $port.Open()
        $port.WriteLine($text)
        $port.Close()
    } catch { }
}

# Windows' error codes are 32 bits and most have the top bit set, which PowerShell reads as a
# negative number; the low 32 bits are what is said.
function Hex([long]$code) { '0x{0:x8}' -f ($code -band 4294967295) }

# A failure with Windows' own code, which the Mac app shows.
function Fail([long]$code, [string]$why) {
    $script:failure = $code
    throw $why
}

# The certificate names what it is for: signing code and nothing else. One that names no use is
# good for every use once it is a trusted root (a web server's too), so it is not trusted either.
function Test-CodeSigningOnly([string]$path) {
    $cert = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $path
    $named = $false
    foreach ($extension in $cert.Extensions) {
        if ($extension -is [System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]) {
            foreach ($use in $extension.EnhancedKeyUsages) {
                if ($use.Value -ne '1.3.6.1.5.5.7.3.3') { return $false }
                $named = $true
            }
        }
    }
    return $named
}

# A test-signed package: its certificate trusted, test signing on. Says whether a restart is owed.
function Trust-TestSigned {
    if (-not (Test-CodeSigningOnly $certificate)) {
        Fail 0x800b0109 'The package''s certificate is for more than signing code, so it is not trusted'
    }
    # certutil with -f, not Import-Certificate: a new Windows has no Trusted Publishers store for the
    # machine yet, and Import-Certificate is refused there (0x80070005) where certutil makes it.
    foreach ($store in 'Root', 'TrustedPublisher') {
        $said = (certutil -f -addstore $store $certificate) -join ' '
        if ($LASTEXITCODE -ne 0) { Fail $LASTEXITCODE "Windows would not trust the package's certificate ($store): $said" }
    }
    Say 'The package is test signed: its certificate is trusted for drivers on this machine'
    $current = (bcdedit /enum '{current}') -join "`n"
    if ($current -match 'testsigning\s+Yes') { return $false }
    bcdedit /set testsigning on | Out-Null
    if ($LASTEXITCODE -ne 0) { Fail $LASTEXITCODE 'Windows would not turn test signing on (is Secure Boot on?)' }
    Say 'Test signing turned on; it takes effect when Windows restarts'
    return $true
}

# The display helper applies the driver's live size requests in the signed-in desktop session.
function Start-DisplayResize {
    if (-not (Test-Path -LiteralPath $resize -PathType Leaf)) { throw "$resize is not there" }
    $action = New-ScheduledTaskAction -Execute $resize
    $trigger = New-ScheduledTaskTrigger -AtLogOn
    $principal = New-ScheduledTaskPrincipal -GroupId 'S-1-5-32-545' -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances Parallel
    # An earlier helper, from wherever it ran, makes way: only one may hold the session.
    $old = Get-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
    if ($old) { Stop-ScheduledTask -InputObject $old -ErrorAction SilentlyContinue }
    foreach ($previous in @(Get-Process -Name GuesthouseResize -ErrorAction SilentlyContinue)) {
        if (-not $previous.WaitForExit(1500)) { $previous.Kill(); [void]$previous.WaitForExit(5000) }
    }
    Register-ScheduledTask -TaskName $task -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
    if (Get-Process explorer -ErrorAction SilentlyContinue) { Start-ScheduledTask -TaskName $task }
    Say 'The display helper starts at every sign-in'
}

# What install.ps1, this script's predecessor, put one folder up: the helper and the panel, which
# now live here. The task is already pointed at the new helper when this runs.
function Remove-EarlierCopies {
    $earlier = Split-Path -Parent $app
    if ((Split-Path -Leaf $earlier) -ne 'Guesthouse') { return }
    foreach ($old in (Join-Path $earlier 'GuesthouseResize.exe'), (Join-Path $earlier 'Kosmodrom')) {
        if (Test-Path -LiteralPath $old) {
            Remove-Item -LiteralPath $old -Recurse -Force -ErrorAction SilentlyContinue
            if (-not (Test-Path -LiteralPath $old)) { Say "The earlier install's $old is removed" }
        }
    }
}

function Remove-DisplayResize {
    $old = Get-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
    if (-not $old) { return }
    Stop-ScheduledTask -InputObject $old -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -InputObject $old -Confirm:$false
    Say 'The display helper''s task is removed'
}

# Whose clipboard program was stopped, for Start-KosmStreamClients to start again.
$script:clipboardUsers = @()

# Release open handles on \\.\Kosm* before pnputil replaces kosmstream.sys so
# upgrades from older drivers (which can bugcheck on live collision teardown) stay clean.
function Stop-KosmStreamClients {
    $stopped = @()
    # Only a sign-in starts the clipboard's program (the Run key), so remember whose it was.
    $script:clipboardUsers = @(Get-Process -Name 'guesthouse-clipboard' -IncludeUserName -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -gt 0 -and $_.UserName } | ForEach-Object { $_.UserName } | Sort-Object -Unique)
    foreach ($taskName in 'GuesthouseAgent', 'Guesthouse Clipboard Resume', 'Guesthouse Osmose') {
        $scheduled = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
        if ($scheduled -and $scheduled.State -eq 'Running') {
            Stop-ScheduledTask -InputObject $scheduled -ErrorAction SilentlyContinue
            $stopped += $taskName
        }
    }
    foreach ($procName in 'GuesthouseOsmose', 'guesthouse-clipboard') {
        foreach ($proc in @(Get-Process -Name $procName -ErrorAction SilentlyContinue)) {
            try {
                if (-not $proc.WaitForExit(1000)) { $proc.Kill(); [void]$proc.WaitForExit(3000) }
            } catch { }
        }
    }
    $agentProcs = @(Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe' OR Name = 'pwsh.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -and $_.CommandLine -match 'guesthouse-agent\.ps1' })
    foreach ($agentProc in $agentProcs) {
        try {
            $running = Get-Process -Id $agentProc.ProcessId -ErrorAction SilentlyContinue
            if ($running) {
                $running.Kill()
                [void]$running.WaitForExit(3000)
            }
        } catch { }
    }
    if ($stopped.Count -gt 0 -or $agentProcs.Count -gt 0) {
        Start-Sleep -Milliseconds 500
        Say 'Stopped Kosm-Bus stream clients before driver update'
    }
    return $stopped
}

function Start-KosmStreamClients([string[]]$StoppedTasks) {
    $hasExplorer = $null -ne (Get-Process -Name explorer -ErrorAction SilentlyContinue)
    $toStart = @('GuesthouseAgent')
    if ($hasExplorer) {
        $toStart += 'Guesthouse Osmose'
    }
    foreach ($taskName in $toStart) {
        if ($StoppedTasks -and ($StoppedTasks -contains $taskName -or $taskName -eq 'GuesthouseAgent')) {
            $scheduled = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
            if ($scheduled) {
                Start-ScheduledTask -InputObject $scheduled -ErrorAction SilentlyContinue
            }
        }
    }
    foreach ($user in $script:clipboardUsers) { Start-ClipboardProgram $user }
    $script:clipboardUsers = @()
}

# Starts the clipboard's program again in the session of the person it was stopped for, with that
# person's own limited rights, as the clipboard's own installer does. The task is gone afterwards.
function Start-ClipboardProgram([string]$User) {
    $program = Join-Path $env:ProgramFiles 'Guesthouse\guesthouse-clipboard.exe'
    if (-not (Test-Path -LiteralPath $program -PathType Leaf)) { return }
    $resume = 'Guesthouse Clipboard Resume'
    try {
        $action = New-ScheduledTaskAction -Execute $program
        $principal = New-ScheduledTaskPrincipal -UserId $User -LogonType Interactive -RunLevel Limited
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero)
        Register-ScheduledTask -TaskName $resume -Action $action -Principal $principal -Settings $settings -Force | Out-Null
        Start-ScheduledTask -TaskName $resume
        for ($i = 0; $i -lt 20; $i++) {
            if (Get-Process -Name 'guesthouse-clipboard' -IncludeUserName -ErrorAction SilentlyContinue |
                Where-Object { $_.UserName -eq $User }) { break }
            Start-Sleep -Milliseconds 250
        }
    } catch {
        Say "The clipboard comes back at the next sign-in: $($_.Exception.Message)"
    } finally {
        Unregister-ScheduledTask -TaskName $resume -Confirm:$false -ErrorAction SilentlyContinue
    }
}

# The names Windows published our driver under (oemN.inf), found by the catalog each names, which
# reads the same in every language (pnputil's own list does not).
function Get-PublishedInfs {
    param([string]$CatalogName = $catalog)
    $found = @()
    foreach ($file in Get-ChildItem -Path (Join-Path $env:windir 'INF') -Filter 'oem*.inf' -ErrorAction SilentlyContinue) {
        if (Select-String -LiteralPath $file.FullName -Pattern "^\s*CatalogFile\s*=\s*$([regex]::Escape($CatalogName))\s*$" -Quiet) {
            $found += $file.Name
        }
    }
    return $found
}

function Install {
    $scanDirs = @($app, $driver)
    if (Test-Path -LiteralPath $kosmbus -PathType Container) { $scanDirs += $kosmbus }
    if (Get-ChildItem -Path $scanDirs -File | Where-Object { $_.Extension -in '.pfx', '.p12', '.pvk', '.key', '.snk' }) {
        Fail 0xe0000001 'The package has a private key in it, which no package may carry'
    }
    if (-not (Test-Path -LiteralPath $inf -PathType Leaf)) { Fail 0xe0000002 "$inf is not there" }
    $restart = $false
    if (Test-Path -LiteralPath $certificate -PathType Leaf) { $restart = Trust-TestSigned }

    # The catalog must check out now, or Windows would turn the driver away; say so before it does.
    foreach ($name in $catalog, 'ruxnwddm.sys') {
        $signature = Get-AuthenticodeSignature -LiteralPath (Join-Path $driver $name)
        if ($signature.Status -ne 'Valid') {
            Fail 0x800b0109 "Windows does not trust the signature of ${name}: $($signature.StatusMessage)"
        }
    }

    $said = (pnputil /add-driver $inf /install) -join ' '
    $code = $LASTEXITCODE
    if ($code -ne 0 -and $code -ne $restartNeeded) {
        Fail $code "Windows turned the driver away with error $(Hex $code): $said"
    }
    if ($code -eq $restartNeeded) { $restart = $true }
    Say 'Windows has the driver'

    if (Test-Path -LiteralPath $kosmbus -PathType Container) {
        foreach ($name in @($kosmbusCatalog) + $kosmbusDrivers) {
            $signature = Get-AuthenticodeSignature -LiteralPath (Join-Path $kosmbus $name)
            if ($signature.Status -ne 'Valid') {
                Fail 0x800b0109 "Windows does not trust the signature of kosmbus\${name}: $($signature.StatusMessage)"
            }
        }
        $stoppedKosmClients = @()
        try {
            $stoppedKosmClients = @(Stop-KosmStreamClients)
            foreach ($infName in $kosmbusInfs) {
                $infPath = Join-Path $kosmbus $infName
                $said = (pnputil /add-driver $infPath /install) -join ' '
                $code = $LASTEXITCODE
                if ($code -ne 0 -and $code -ne $restartNeeded -and $code -ne $alreadyExists) {
                    Fail $code "Windows turned the Kosm-Bus driver ($infName) away with error $(Hex $code): $said"
                }
                if ($code -eq $restartNeeded) { $restart = $true }
            }
        } finally {
            Start-KosmStreamClients $stoppedKosmClients
        }
        Say 'Windows has the Kosm-Bus drivers'
    }

    try { Start-DisplayResize } catch { Fail 0xe0000004 "The display helper could not be set up: $($_.Exception.Message)" }
    try { & (Join-Path $app 'media.ps1') install } catch { Fail 0xe0000005 "Video decoder setup failed: $($_.Exception.Message)" }
    Say 'Media Foundation has the Guesthouse H.264 and HEVC decoder'
    Remove-EarlierCopies

    Tell-Host 'guesthouse: driver installed'
    if ($restart) {
        Say 'Windows has to restart before it uses the driver'
        exit $restartNeeded
    }
}

function Uninstall {
    try { & (Join-Path $app 'media.ps1') uninstall } catch { Fail 0xe0000005 "Video decoder removal failed: $($_.Exception.Message)" }
    Say 'The Guesthouse video decoder is unregistered'
    Remove-DisplayResize
    $restart = $false
    foreach ($catName in $kosmbusCatalog, $catalog) {
        foreach ($name in Get-PublishedInfs $catName) {
            $said = (pnputil /delete-driver $name /uninstall /force) -join ' '
            $code = $LASTEXITCODE
            if ($code -ne 0 -and $code -ne $restartNeeded) {
                Fail $code "Windows would not remove the driver ($name) with error $(Hex $code): $said"
            }
            if ($code -eq $restartNeeded) { $restart = $true }
            Say "The driver ($name) is out of Windows"
        }
    }
    Tell-Host 'guesthouse: driver removed'
    if ($restart) { exit $restartNeeded }
}

$failure = 1
try {
    Say "setup.ps1 $Verb"
    if ($Verb -eq 'install') { Install } else { Uninstall }
    exit 0
} catch {
    Tell-Host "guesthouse: driver failed $(Hex $failure)"
    Say "FAILED: $($_.Exception.Message)"
    exit 1
}
