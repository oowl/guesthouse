# SPDX-License-Identifier: GPL-2.0-or-later
# Installs the clipboard's helper for everyone who signs in to this machine. It compiles
# guesthouse-clipboard.cs, from the folder this script is in, with the C# compiler that comes with
# Windows into Program Files, where only an administrator can change it, and names it in the
# machine's Run key, which starts it in each person's own session at sign-in, with their ordinary
# rights. Then it lets those rights open the clipboard's port (below). Run as an administrator: by
# the Mac app's first logon from the install stick, or by a driver update with the new source
# beside it. Exits 1 if the helper could not be installed, 2 if it is in but its port is not open
# to a person's ordinary rights, 3 if Windows must restart for its ports, and 4 if it is in but the
# old class-wide port policy could not be looked at or undone. The machine works as before in each
# case.
$ErrorActionPreference = 'Stop'
$folder = Join-Path $env:ProgramFiles 'Guesthouse'
$program = Join-Path $folder 'guesthouse-clipboard.exe'
$runKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
try {
    $source = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'guesthouse-clipboard.cs'), [Text.Encoding]::UTF8)
    New-Item -ItemType Directory -Force -Path $folder | Out-Null
    $remove = Join-Path $folder 'guesthouse-remove.ps1'
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'guesthouse-remove.ps1') -Destination $remove -Force
    # A helper that runs holds its file. An update stops it; the next sign-in starts the new one.
    foreach ($process in @(Get-Process -Name guesthouse-clipboard -ErrorAction SilentlyContinue)) {
        if ($process.Path -eq $program) {
            $process.Kill()
            if (!$process.WaitForExit(5000)) { throw 'Clipboard is still in use' }
        }
    }
    Remove-Item -LiteralPath $program -Force -ErrorAction SilentlyContinue
    $references = 'System.Windows.Forms', 'System.Drawing', 'System.Web.Extensions.dll', 'System.Core.dll', 'Microsoft.CSharp.dll'
    Add-Type -TypeDefinition $source -ReferencedAssemblies $references -OutputAssembly $program `
        -OutputType WindowsApplication -IgnoreWarnings
    Set-ItemProperty -Path $runKey -Name GuesthouseClipboard -Value ('"{0}"' -f $program)

    # Same limited group logon task as Guesthouse Display Resize. Never run
    # the session executable directly from this elevated installer.
    $sourceExe = Join-Path $PSScriptRoot 'GuesthouseOsmose.exe'
    if (Test-Path -LiteralPath $sourceExe -PathType Leaf) {
        $exe = Join-Path $folder 'GuesthouseOsmose.exe'
        $task = 'Guesthouse Osmose'
        $old = Get-ScheduledTask -TaskName $task -ErrorAction SilentlyContinue
        if ($old) { Stop-ScheduledTask -InputObject $old }
        foreach ($process in @(Get-Process GuesthouseOsmose -ErrorAction SilentlyContinue)) {
            if ($process.Path -eq $exe -and !$process.WaitForExit(1500)) {
                $process.Kill()
                if (!$process.WaitForExit(5000)) { throw 'Osmose is still in use' }
            }
        }
        Copy-Item -LiteralPath $sourceExe -Destination $exe -Force
        if ((Get-FileHash -LiteralPath $exe).Hash -ne (Get-FileHash -LiteralPath $sourceExe).Hash) {
            throw 'Osmose copy failed'
        }
        $migration = Join-Path $folder 'guesthouse-osmose-logon.ps1'
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'guesthouse-osmose-logon.ps1') -Destination $migration -Force
        $options = '-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File "{0}"' -f $migration
        $prepare = New-ScheduledTaskAction -Execute "$PSHOME\powershell.exe" -Argument $options
        $action = New-ScheduledTaskAction -Execute $exe
        $trigger = New-ScheduledTaskTrigger -AtLogOn
        $principal = New-ScheduledTaskPrincipal -GroupId 'S-1-5-32-545' -RunLevel Limited
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances Parallel
        Register-ScheduledTask -TaskName $task -Action @($prepare,$action) -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
        if (Get-Process explorer -ErrorAction SilentlyContinue) { Start-ScheduledTask -TaskName $task }
    }
} catch {
    exit 1
}

# Only this device, until removal or reboot. The SYSTEM agent renews the
# individual grants on boot, including when vioser needed a restart.
$portSecurity = 'D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFW;;;IU)'
$port = '\\.\Global\com.ruxn.guesthouse.clipboard'
$kosmPort = '\\.\KosmClipboard'
$interactive = 'S-1-5-4'

Add-Type -Namespace Guesthouse -Name Port -MemberDefinition @'
[DllImport("advapi32.dll", SetLastError = true)]
public static extern bool SetKernelObjectSecurity(Microsoft.Win32.SafeHandles.SafeFileHandle handle,
    uint wanted, byte[] descriptor);
[DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern Microsoft.Win32.SafeHandles.SafeFileHandle CreateFileW(string name,
    uint access, uint share, IntPtr security, uint creation, uint flags, IntPtr template);
[DllImport("advapi32.dll", SetLastError = true)]
public static extern bool GetKernelObjectSecurity(Microsoft.Win32.SafeHandles.SafeFileHandle handle,
    uint wanted, byte[] descriptor, uint size, out uint needed);
'@

# Whether the port, as it is now, lets the people signed in read and write it: $null when there
# is no port to look at.
function Grant-Clipboard {
    $ACCESS = 0x60000; # READ_CONTROL and WRITE_DAC
    $OPEN_EXISTING = 3; $DACL_SECURITY_INFORMATION = 4
    $any = $false
    foreach ($path in @($port, $kosmPort)) {
        $handle = [Guesthouse.Port]::CreateFileW($path, $ACCESS, 0, [IntPtr]::Zero, $OPEN_EXISTING, 0, [IntPtr]::Zero)
        if ($handle.IsInvalid) { continue }
        $any = $true
        try {
            $acl = New-Object Security.AccessControl.RawSecurityDescriptor $portSecurity
            $bytes = New-Object byte[] $acl.BinaryLength
            $acl.GetBinaryForm($bytes, 0)
            if (![Guesthouse.Port]::SetKernelObjectSecurity($handle, $DACL_SECURITY_INFORMATION, $bytes)) { return $false }
            $descriptor = New-Object byte[] 4096
            $size = 0
            $read = [Guesthouse.Port]::GetKernelObjectSecurity($handle, $DACL_SECURITY_INFORMATION, $descriptor, 4096, [ref]$size)
            if (-not $read) { return $false }
        } finally {
            $handle.Close()
        }
        $granted = 0L
        foreach ($ace in (New-Object Security.AccessControl.RawSecurityDescriptor $descriptor, 0).DiscretionaryAcl) {
            if ($ace.AceQualifier -eq 'AccessAllowed' -and $ace.SecurityIdentifier.Value -eq $interactive) {
                $granted = $granted -bor ([int64]$ace.AccessMask -band 0xFFFFFFFFL)
            }
        }
        # Windows keeps the rights either as they were asked for (generic) or as a file's.
        $GENERIC_READ = 0x80000000L; $GENERIC_WRITE = 0x40000000L
        $FILE_GENERIC_READ = 0x120089L; $FILE_GENERIC_WRITE = 0x120116L
        $reads = ($granted -band $GENERIC_READ) -or (($granted -band $FILE_GENERIC_READ) -eq $FILE_GENERIC_READ)
        $writes = ($granted -band $GENERIC_WRITE) -or (($granted -band $FILE_GENERIC_WRITE) -eq $FILE_GENERIC_WRITE)
        if (-not ($reads -and $writes)) { return $false }
    }
    if (-not $any) { return $null }
    return $true
}

try {
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $remove -ResetPortClassOnly | Out-Null
    $reset = $LASTEXITCODE
    if ($reset -notin 0,3) { exit 4 }
    if ((Grant-Clipboard) -eq $false) { exit 2 }
    # A slow update can finish after Explorer already ran the old Run entry.
    # Start the replacement in that user's session with the same limited rights.
    # Its per-session mutex also covers a concurrent Run launch. No logon trigger.
    if ($reset -eq 0 -and (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'GHRUN.TXT'))) {
        $resume = 'Guesthouse Clipboard Resume'
        $desktop = Get-Process explorer -IncludeUserName -ErrorAction SilentlyContinue |
            Where-Object { $_.SessionId -gt 0 -and $_.UserName } | Select-Object -First 1
        if ($desktop) {
            $start = New-ScheduledTaskAction -Execute $program
            $owner = New-ScheduledTaskPrincipal -UserId $desktop.UserName -LogonType Interactive -RunLevel Limited
            $options = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero)
            Register-ScheduledTask -TaskName $resume -Action $start -Principal $owner -Settings $options -Force | Out-Null
            try {
                Start-ScheduledTask -TaskName $resume
                for ($i = 0; $i -lt 20; $i++) {
                    if (Get-Process guesthouse-clipboard -ErrorAction SilentlyContinue | Where-Object {
                        $_.SessionId -eq $desktop.SessionId -and $_.Path -eq $program
                    }) { break }
                    Start-Sleep -Milliseconds 250
                }
            } finally { Unregister-ScheduledTask -TaskName $resume -Confirm:$false }
        }
    }
    # Recreate every device after undoing the old class-wide policy, including
    # the agent port which the old agent may still be holding exclusively.
    exit $reset
} catch { exit 2 }
