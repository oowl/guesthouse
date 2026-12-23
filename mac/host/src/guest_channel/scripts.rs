// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guest-side virtio-serial agent scripts installed into Windows and Linux guests.

/// PowerShell agent script running inside Windows guests on `\\.\Global\com.ruxn.guesthouse.agent`.
pub const WIN_AGENT_FILE: &str = "guesthouse-agent.ps1";
/// Installer helper that registers `GuesthouseAgent` scheduled task during first logon.
pub const WIN_INSTALL_FILE: &str = "guesthouse-agent-install.ps1";

/// Python agent daemon running inside Linux guests on `/dev/virtio-ports/com.ruxn.guesthouse.agent`.
pub const LINUX_AGENT_FILE: &str = "guesthouse-guest-agent.py";
/// Systemd unit file installed inside Ubuntu, Debian, and Fedora guests.
pub const LINUX_SERVICE_FILE: &str = "guesthouse-guest-agent.service";

/// Shared by the agent installer and the start task before either writes a script as SYSTEM.
pub const WIN_LOCK_FOLDER: &str = include_str!("Protect-GuesthouseFolder.ps1");

pub const WIN_INSTALL_SCRIPT: &str = concat!(
    r#"# Guesthouse: installs and starts the virtio-serial guest agent task on Windows.
param([string]$Drive)
$ErrorActionPreference = 'Stop'
$dir = 'C:\ProgramData\Guesthouse'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
"#,
    include_str!("Protect-GuesthouseFolder.ps1"),
    r#"$src = Join-Path $PSScriptRoot 'guesthouse-agent.ps1'
$dst = Join-Path $dir 'guesthouse-agent.ps1'
if (Get-ScheduledTask -TaskName GuesthouseAgentRestart -ErrorAction SilentlyContinue) {
    throw 'Helper recovery in progress'
}
$pattern = '(?m)^\$helperVersion = (\d+)\s*$'
if ([IO.File]::ReadAllText($src) -notmatch $pattern) { throw 'Missing agent version' }
$version = [int]$Matches[1]
$existing = Test-Path -LiteralPath $dst -PathType Leaf
if ($existing) {
    if (((Get-Item -LiteralPath $dst -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        (Get-Acl -LiteralPath $dst).GetOwner([Security.Principal.SecurityIdentifier]).Value -notin 'S-1-5-18','S-1-5-32-544') {
        throw 'Unsafe agent file'
    }
    if ([IO.File]::ReadAllText($dst) -match $pattern -and [int]$Matches[1] -gt $version) {
        'guesthouse: agent installed newer'
        exit 0
    }
}
$new = Join-Path $dir ([IO.Path]::GetRandomFileName())
$old = Join-Path $dir ([IO.Path]::GetRandomFileName())
Copy-Item -LiteralPath $src -Destination $new
$tokens = $null; $errors = $null
[void][Management.Automation.Language.Parser]::ParseFile($new, [ref]$tokens, [ref]$errors)
if ($errors.Count -or (Get-FileHash -LiteralPath $src).Hash -ne (Get-FileHash -LiteralPath $new).Hash) {
    [IO.File]::Delete($new)
    throw 'Invalid agent script'
}
$task = Get-ScheduledTask -TaskName GuesthouseAgent -ErrorAction SilentlyContinue
$installed = $null
$placed = $false
try {
    # IgnoreNew can silently drop a start while the previous process retires.
    # Check the instance list as well as State, just like the restart worker.
    $scheduler = New-Object -ComObject Schedule.Service
    $scheduler.Connect()
    $folder = $scheduler.GetFolder('\')
    if ($task) {
        $prior = $folder.GetTask('GuesthouseAgent')
        if ($prior.State -eq 4 -or $prior.GetInstances(0).Count) { $prior.Stop(0) }
        $watch = [Diagnostics.Stopwatch]::StartNew()
        while ($prior.State -eq 4 -or $prior.GetInstances(0).Count) {
            if ($watch.Elapsed.TotalSeconds -ge 10) { throw 'Previous helper did not stop' }
            Start-Sleep -Milliseconds 100
        }
    }
    if ($existing) { [IO.File]::Replace($new, $dst, $old) }
    else { [IO.File]::Move($new, $dst) }
    $placed = $true

$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$dst`""
$trigger = New-ScheduledTaskTrigger -AtStartup
$principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -RestartCount 99 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit (New-TimeSpan -Days 3650)
Register-ScheduledTask -TaskName 'GuesthouseAgent' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
$installed = $folder.GetTask('GuesthouseAgent')
$log = Join-Path $dir 'agent.log'
$before = [IO.File]::GetLastWriteTimeUtc($log)
$instance = $installed.Run($null)
$watch = [Diagnostics.Stopwatch]::StartNew()
while ($installed.State -ne 4 -or !$installed.GetInstances(0).Count) {
    if ($watch.Elapsed.TotalSeconds -ge 10) { throw 'Helper task did not start' }
    Start-Sleep -Milliseconds 100
}
# Running can mean PowerShell is still checking the script. Watch for an early
# exit, allowing a fresh startup message to end the wait. Logging is optional,
# and on first logon the serial driver may still need a restart.
$watch.Restart()
do {
    Start-Sleep -Milliseconds 200
    if ($installed.State -ne 4 -or !$installed.GetInstances(0).Count) {
        'guesthouse: agent failed startup-' + $installed.LastTaskResult
        throw 'Helper task exited during startup'
    }
    if ([IO.File]::GetLastWriteTimeUtc($log) -ne $before -and
        ((Get-Content -LiteralPath $log -Tail 4 -ErrorAction SilentlyContinue) -match '^\[.+\] agent starting$')) { break }
} while ($watch.Elapsed.TotalSeconds -lt 10)
} catch {
    if ($installed -and !$task) { Unregister-ScheduledTask -TaskName GuesthouseAgent -Confirm:$false }
    if ([IO.File]::Exists($old)) {
        if ([IO.File]::Exists($dst)) { [IO.File]::Replace($old, $dst, $new) }
        else { [IO.File]::Move($old, $dst) }
    } elseif ($placed -and !$existing) { [IO.File]::Delete($dst) }
    if ($task) { Start-ScheduledTask -TaskName GuesthouseAgent -ErrorAction SilentlyContinue }
    throw
} finally { [IO.File]::Delete($new) }
[IO.File]::Delete($old)
'guesthouse: agent installed ok'
"#
);

/// Sent through `report`, which every Windows helper has, so an installed one needs no update.
pub const WIN_LOCK_SCRIPT: &str = include_str!("Get-GuesthouseLock.ps1");

/// Sent to helper 1 through apply_lean. A separate SYSTEM task owns both swap and rollback.
pub const WIN_HELPER_UPDATE_SCRIPT: &str = include_str!("Update-GuesthouseHelper.ps1");

pub const WIN_AGENT_SCRIPT: &str = concat!(
    r#"# Guesthouse: lightweight virtio-serial guest agent (no listening network ports).
param([switch]$GpuBusy)
$ErrorActionPreference = 'Continue'
# 2: hello with clock answers clock_ms, adjust_clock. 3: sync, before a snapshot of the running
# machine. 4: tools_health, individual device permissions and Lean directory checks.
$helperVersion = 4
$script:confirmedHere = $false
$portName = '\\.\Global\com.ruxn.guesthouse.agent'
$kosmPortName = '\\.\KosmAgent'
$dropRoot = 'C:\ProgramData\Guesthouse\DropStaging'
$drops = @{}

$code = @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

public static class GhVioPort {
    const uint GENERIC_READ = 0x80000000;
    const uint GENERIC_WRITE = 0x40000000;
    const uint OPEN_EXISTING = 3;
    const uint FILE_FLAG_OVERLAPPED = 0x40000000;
    const int ERROR_CANT_WAIT = 554;
    const int ERROR_OPERATION_ABORTED = 995;
    const int ERROR_NO_SYSTEM_RESOURCES = 1450;

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa, uint disp, uint flags, IntPtr tmpl);
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool CancelIoEx(SafeFileHandle handle, IntPtr overlapped);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern bool GetVolumeInformation(string root, IntPtr name, uint size, IntPtr serial,
        IntPtr maxComponent, out uint flags, IntPtr fileSystem, uint fileSystemSize);

    public static bool ReadOnlyVolume(string letter) {
        const uint FILE_READ_ONLY_VOLUME = 0x00080000;
        uint flags;
        if (!GetVolumeInformation(letter + @":\", IntPtr.Zero, 0, IntPtr.Zero, IntPtr.Zero,
                                  out flags, IntPtr.Zero, 0))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        return (flags & FILE_READ_ONLY_VOLUME) != 0;
    }

    static int Win32Error(IOException e) { return e.HResult & 0xFFFF; }

    [DllImport("advapi32.dll", SetLastError = true)]
    static extern bool SetKernelObjectSecurity(SafeFileHandle handle, uint information, byte[] descriptor);

    // Per device object, never inherited by a new port. Named constants here
    // are the complete list. In particular no request supplies a device path.
    public static void GrantSessionPorts() {
        var acl = new System.Security.AccessControl.RawSecurityDescriptor(
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFW;;;IU)");
        var bytes = new byte[acl.BinaryLength];
        acl.GetBinaryForm(bytes, 0);
        const uint WRITE_DAC = 0x40000, DACL_SECURITY_INFORMATION = 4;
        foreach (string name in new string[] { "clipboard", "apps", "vdec" }) {
            using (var h = CreateFileW(@"\\.\Global\com.ruxn.guesthouse." + name, WRITE_DAC, 0,
                    IntPtr.Zero, OPEN_EXISTING, 0, IntPtr.Zero)) {
                if (h.IsInvalid) continue; // optional or already held by its user
                if (!SetKernelObjectSecurity(h, DACL_SECURITY_INFORMATION, bytes))
                    throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            }
        }
        foreach (string name in new string[] { "KosmClipboard", "KosmApps", "KosmVdec" }) {
            using (var h = CreateFileW(@"\\.\" + name, WRITE_DAC, 0,
                    IntPtr.Zero, OPEN_EXISTING, 0, IntPtr.Zero)) {
                if (h.IsInvalid) continue; // optional or already held by its user
                if (!SetKernelObjectSecurity(h, DACL_SECURITY_INFORMATION, bytes))
                    throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            }
        }
    }

    public static FileStream Open(string path) {
        var h = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, IntPtr.Zero);
        if (h.IsInvalid) throw new IOException("virtio-serial open failed: " + Marshal.GetLastWin32Error());
        return new FileStream(h, FileAccess.ReadWrite, 1, true);
    }

    public static FileStream OpenAny(string[] paths) {
        int lastError = 0;
        foreach (string path in paths) {
            var h = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, IntPtr.Zero, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, IntPtr.Zero);
            if (!h.IsInvalid) return new FileStream(h, FileAccess.ReadWrite, 1, true);
            lastError = Marshal.GetLastWin32Error();
            h.Dispose();
        }
        throw new IOException("virtio-serial open failed: " + lastError);
    }

    public static string ReadLine(FileStream port, List<byte> pending, int probeMs) {
        var buf = new byte[65536];
        while (true) {
            int nl = pending.IndexOf((byte)'\n');
            if (nl >= 0) {
                var lineBytes = pending.GetRange(0, nl).ToArray();
                pending.RemoveRange(0, nl + 1);
                return Encoding.UTF8.GetString(lineBytes).TrimEnd('\r');
            }
            if (pending.Count > 1048576) throw new IOException("guest agent request line too long");
            IAsyncResult ar;
            try {
                ar = port.BeginRead(buf, 0, buf.Length, null, null);
            } catch (IOException e) {
                int code = Win32Error(e);
                if (code == ERROR_NO_SYSTEM_RESOURCES || code == ERROR_CANT_WAIT) { Thread.Sleep(150); continue; }
                throw;
            }
            bool done = ar.AsyncWaitHandle.WaitOne(probeMs);
            if (!done) CancelIoEx(port.SafeFileHandle, IntPtr.Zero);
            int n = 0;
            try {
                n = port.EndRead(ar);
            } catch (OperationCanceledException) {
                n = 0;
            } catch (IOException e) {
                int code = Win32Error(e);
                if (code == ERROR_OPERATION_ABORTED) n = 0;
                else if (code == ERROR_NO_SYSTEM_RESOURCES || code == ERROR_CANT_WAIT) { Thread.Sleep(150); continue; }
                else throw;
            }
            if (n == 0) {
                if (done) {
                    pending.Clear();
                    Thread.Sleep(100);
                }
                continue;
            }
            for (int i = 0; i < n; i++) pending.Add(buf[i]);
        }
    }

    public static void WriteLine(FileStream port, string text) {
        var bytes = Encoding.UTF8.GetBytes(text + "\n");
        var sw = Stopwatch.StartNew();
        int at = 0;
        while (at < bytes.Length) {
            int chunk = Math.Min(32768, bytes.Length - at);
            try {
                port.Write(bytes, at, chunk);
                at += chunk;
            } catch (IOException e) {
                if (Win32Error(e) != ERROR_CANT_WAIT || sw.ElapsedMilliseconds >= 5000) throw;
                Thread.Sleep(50);
            }
        }
        port.Flush();
    }

    [StructLayout(LayoutKind.Sequential)]
    struct LASTINPUTINFO { public uint cbSize; public uint dwTime; }
    [DllImport("user32.dll")]
    static extern bool GetLastInputInfo(ref LASTINPUTINFO info);

    public static long IdleSeconds() {
        var info = new LASTINPUTINFO { cbSize = (uint)Marshal.SizeOf(typeof(LASTINPUTINFO)) };
        if (!GetLastInputInfo(ref info)) return -1;
        uint now = (uint)Environment.TickCount;
        return (now - info.dwTime) / 1000;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct WTS_SESSION_INFO { public uint SessionId; public string pWinStationName; public int State; }
    [DllImport("wtsapi32.dll", SetLastError = true)]
    static extern bool WTSEnumerateSessionsW(IntPtr server, uint reserved, uint version, out IntPtr ppSessionInfo, out uint count);
    [DllImport("wtsapi32.dll")]
    static extern void WTSFreeMemory(IntPtr memory);

    // SYSTEM's own drive table is unrelated to the interactive user's.
    [DllImport("wtsapi32.dll")]
    static extern bool WTSQueryUserToken(uint session, out IntPtr token);
    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr handle);
    [DllImport("mpr.dll", CharSet = CharSet.Unicode)]
    static extern int WNetGetConnectionW(string drive, StringBuilder remote, ref int length);

    public static int ActiveSession() {
        foreach (string row in Sessions().Split('\n')) {
            string[] fields = row.Split('|');
            int id;
            if (fields.Length >= 2 && fields[1] == "0" && Int32.TryParse(fields[0], out id) && id > 0) return id;
        }
        return -1;
    }

    public static string ShareState(uint session) {
        IntPtr token;
        if (!WTSQueryUserToken(session, out token)) return "unknown";
        try {
            using (System.Security.Principal.WindowsIdentity.Impersonate(token)) {
                var remote = new StringBuilder(512);
                for (char c = 'A'; c <= 'Z'; c++) {
                    int length = remote.Capacity;
                    if (WNetGetConnectionW(c + ":", remote, ref length) != 0) continue;
                    string path = remote.ToString();
                    if (path.StartsWith(@"\\10.0.2.4\", StringComparison.OrdinalIgnoreCase) ||
                        path.StartsWith(@"\\10.0.2.4@80\", StringComparison.OrdinalIgnoreCase) ||
                        path.StartsWith("http://10.0.2.4/", StringComparison.OrdinalIgnoreCase)) return "ready";
                }
            }
        } finally { CloseHandle(token); }
        return "installed";
    }

    public static string Sessions() {
        IntPtr ptr; uint count;
        if (!WTSEnumerateSessionsW(IntPtr.Zero, 0, 1, out ptr, out count)) return "";
        try {
            var sb = new StringBuilder();
            int sz = Marshal.SizeOf(typeof(WTS_SESSION_INFO));
            for (uint i = 0; i < count; i++) {
                var row = (WTS_SESSION_INFO)Marshal.PtrToStructure(IntPtr.Add(ptr, (int)(i * sz)), typeof(WTS_SESSION_INFO));
                sb.AppendLine(row.SessionId + "|" + row.State + "|" + (row.pWinStationName ?? ""));
            }
            return sb.ToString();
        } finally { WTSFreeMemory(ptr); }
    }
}

'@
$logPath = 'C:\ProgramData\Guesthouse\agent.log'
function Write-AgentLog([string]$msg) {
    try {
        if ((Test-Path $logPath) -and ((Get-Item $logPath).Length -gt 262144)) {
            $tail = (Get-Content -Raw -ErrorAction SilentlyContinue $logPath)
            if ($tail -and $tail.Length -gt 65536) {
                Set-Content -Path $logPath -Value $tail.Substring($tail.Length - 65536) -Encoding UTF8
            }
        }
        $ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
        Add-Content -Path $logPath -Value "[$ts] $msg" -Encoding UTF8
    } catch {}
}

function Get-RuxnDriverVersion {
    try {
        $vc = Get-CimInstance Win32_VideoController -ErrorAction SilentlyContinue | Where-Object {
            $_.PNPDeviceID -like 'PCI\VEN_1AF4&DEV_10F1*'
        } | Select-Object -First 1
        if ($vc -and $vc.DriverVersion) { return [string]$vc.DriverVersion }
        $device = Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object {
            $_.InstanceId -like 'PCI\VEN_1AF4&DEV_10F1*'
        } | Select-Object -First 1
        if ($device) {
            $version = Get-PnpDeviceProperty -InstanceId $device.InstanceId -KeyName 'DEVPKEY_Device_DriverVersion' -ErrorAction SilentlyContinue
            if ($version.Data) { return [string]$version.Data }
        }
    } catch {}
    return ''
}

try { Add-Type -TypeDefinition $code -Language CSharp } catch { Write-AgentLog ("Add-Type: " + $_.Exception.Message) }

function Active-DesktopDir {
    try {
        $owner = (Get-CimInstance Win32_Process -Filter "Name='explorer.exe'" | Select-Object -First 1).GetOwner()
        if ($owner.User) {
            $prof = Get-CimInstance Win32_UserProfile | Where-Object { $_.LocalPath -like "*\$($owner.User)" } | Select-Object -First 1
            if ($prof -and (Test-Path (Join-Path $prof.LocalPath 'Desktop'))) {
                return (Join-Path $prof.LocalPath 'Desktop')
            }
        }
    } catch {}
    return [Environment]::GetFolderPath('Desktop')
}

# Load the same reader that can be run interactively, without entering its CLI loop.
. {
"#,
    include_str!("Get-GuesthouseGpu.ps1"),
    r#"} -Library
"#,
    include_str!("Get-GuesthouseTools.ps1"),
    r#"function Handle-Request($req) {
    $op = [string]$req.op
    switch ($op) {
        'tools_health' {
            if ($req.health -eq 1) { return Get-GuesthouseTools }
            return @{ ok = $false }
        }
        'hello' {
            if ($req.clock) {
                return @{ ok = $true; guest = 'windows'; version = $helperVersion; clock_ms = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }
            }
            $drv = Get-RuxnDriverVersion
            $r = @{ ok = $true; guest = 'windows'; version = $helperVersion }
            if ($drv) { $r['driver_version'] = $drv }
            return $r
        }
        'confirm_helper' {
            # Only the Mac that received the new clock hello asks us to commit.
            $dir = 'C:\Program Files\GuesthouseAgentUpdate'
            # A reply may be lost after the atomic rename. Only the same running
            # process may repeat its acknowledgement of this completed update.
            if (!$script:confirmedHere) {
                [IO.File]::Move("$dir\pending", "$dir\confirmed")
                $script:confirmedHere = $true
            } elseif (![IO.File]::Exists("$dir\confirmed") -or
                      [IO.File]::Exists("$dir\pending") -or [IO.File]::Exists("$dir\cancelled")) {
                throw 'No confirmed update for this helper'
            }
            return @{ ok = $true; confirmed = $true }
        }
        'adjust_clock' {
            # A delayed request or a clock already stepped by the time service is stale.
            $age = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() - [long]$req.sample_ms
            if ($age -ge 0 -and $age -le 500) {
                Set-Date -Adjust ([TimeSpan]::FromMilliseconds([long]$req.delta_ms)) -ErrorAction Stop | Out-Null
            }
            return @{ ok = $true }
        }
        'sync' {
            # A read-only disk or volume has nothing to flush. A failure on one
            # writable drive must not keep the remaining drives from being flushed.
            $failure = $null
            $volumes = Get-Volume -ErrorAction Stop
            foreach ($volume in $volumes) {
                if ($volume.DriveType -ne 'Fixed' -or -not $volume.DriveLetter) { continue }
                $letter = $volume.DriveLetter
                try {
                    $partition = Get-Partition -DriveLetter $letter -ErrorAction Stop
                    $disk = Get-Disk -Number $partition.DiskNumber -ErrorAction Stop
                    if ($disk.IsReadOnly -or $partition.IsReadOnly -or [GhVioPort]::ReadOnlyVolume($letter)) {
                        continue
                    }
                    Write-VolumeCache -DriveLetter $letter -ErrorAction Stop
                } catch {
                    $failure = $_.Exception.Message
                }
            }
            if ($failure) { throw $failure }
            return @{ ok = $true }
        }
        'resources' {
            $sample = @{ ok = $true }
            $cpu = Get-CimInstance Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'" -ErrorAction SilentlyContinue
            if ($null -ne $cpu.PercentProcessorTime) { $sample.cpu_percent = [double]$cpu.PercentProcessorTime }
            $os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue
            if ($null -ne $os.FreePhysicalMemory -and $os.TotalVisibleMemorySize -gt 0) {
                $sample.memory_total_bytes = [uint64]$os.TotalVisibleMemorySize * 1024
                $sample.memory_used_bytes = $sample.memory_total_bytes - [uint64]$os.FreePhysicalMemory * 1024
            }
            $gpu = Get-GuestGpuPercent
            if ($null -ne $gpu) { $sample.gpu_percent = $gpu; $sample.gpu_source = $script:gpuSource }
            return $sample
        }
        'logs' {
            $out = @()
            foreach ($p in @('C:\Windows\Temp\guesthouse-driver.log', 'C:\ProgramData\Guesthouse\agent.log')) {
                if (Test-Path $p) {
                    # Get-Content's strings carry properties, which ConvertTo-Json writes out as an object.
                    # A log that is still being written to is read all the same.
                    $reader = $null
                    $txt = try {
                        $reader = New-Object IO.StreamReader ([IO.File]::Open($p, 'Open', 'Read', 'ReadWrite'))
                        $reader.ReadToEnd()
                    } catch { '' } finally { if ($reader) { $reader.Dispose() } }
                    if ($txt) {
                        if ($txt.Length -gt 65536) { $txt = $txt.Substring($txt.Length - 65536) }
                        $out += @{ name = [string](Split-Path $p -Leaf); text = [string]$txt }
                    }
                }
            }
            return @{ ok = $true; logs = $out }
        }
        'report' {
            # A problem report: the host sends guest/windows/report.ps1, the one every host has its
            # guest run, and takes its parts apart itself, so a newer host's script runs here as it is.
            $text = ''
            if ($req.script) {
                $text = & ([scriptblock]::Create([string]$req.script)) 2>$null | Out-String -Width 4096
            }
            # Within what the host reads of one answer, once JSON has escaped it.
            if ($text.Length -gt 300000) { $text = $text.Substring(0, 300000) }
            return @{ ok = $true; text = $text }
        }
        'idle' {
            $secs = [GhVioPort]::IdleSeconds()
            $power = try { (powercfg /requests | Out-String) } catch { '' }
            $sessions = try { [GhVioPort]::Sessions() } catch { '' }
            return @{ ok = $true; input_seconds = $secs; power = $power; sessions = $sessions }
        }
        'drop_begin' {
            $id = [string]$req.id
            $name = Split-Path ([string]$req.name) -Leaf
            if (-not $id -or -not $name) { return @{ ok = $false; error = 'Missing file name.' } }
            $temp = Join-Path $dropRoot ($id + '.part')
            $fs = [System.IO.File]::Create($temp)
            $drops[$id] = @{ fs = $fs; temp = $temp; name = $name }
            return @{ ok = $true }
        }
        'drop_chunk' {
            $d = $drops[[string]$req.id]
            if (-not $d) { return @{ ok = $false; error = 'Unknown transfer.' } }
            $bytes = [Convert]::FromBase64String([string]$req.data)
            $d.fs.Write($bytes, 0, $bytes.Length)
            return @{ ok = $true }
        }
        'drop_end' {
            $id = [string]$req.id
            $d = $drops[$id]
            if (-not $d) { return @{ ok = $false; error = 'Unknown transfer.' } }
            $d.fs.Close()
            $drops.Remove($id)
            $destDir = Active-DesktopDir
            if (-not $destDir) { $destDir = 'C:\Users\Public\Desktop' }
            New-Item -ItemType Directory -Force -Path $destDir | Out-Null
            Move-Item -Force $d.temp (Join-Path $destDir $d.name)
            return @{ ok = $true; path = (Join-Path $destDir $d.name) }
        }
        'set_remote_access' {
            if ($null -ne $req.PSObject.Properties['remote_desktop']) {
                $on = [bool]$req.remote_desktop
                Set-ItemProperty -Path 'HKLM:\System\CurrentControlSet\Control\Terminal Server' -Name 'fDenyTSConnections' -Value ($(if ($on) { 0 } else { 1 }))
                if ($on) { Enable-NetFirewallRule -Group '@FirewallAPI.dll,-28752' -ErrorAction SilentlyContinue }
                else { Disable-NetFirewallRule -Group '@FirewallAPI.dll,-28752' -ErrorAction SilentlyContinue }
            }
            if ($null -ne $req.PSObject.Properties['ssh']) {
                $on = [bool]$req.ssh
                $svc = Get-Service sshd -ErrorAction SilentlyContinue
                if ($svc) {
                    Set-Service -Name sshd -StartupType ($(if ($on) { 'Automatic' } else { 'Disabled' }))
                    if ($on) { Start-Service sshd } else { Stop-Service sshd -Force -ErrorAction SilentlyContinue }
                } elseif ($on) {
                    return @{ ok = $false; error = 'OpenSSH Server is not installed in Windows.' }
                }
            }
            return @{ ok = $true }
        }
        'set_account' {
            $act = [string]$req.action
            $user = [string]$req.account
            $pw = ConvertTo-SecureString ([string]$req.password) -AsPlainText -Force
            if ($act -eq 'create') {
                New-LocalUser -Name $user -Password $pw -PasswordNeverExpires | Out-Null
                Add-LocalGroupMember -Group 'Administrators' -Member $user -ErrorAction SilentlyContinue
            } else {
                Set-LocalUser -Name $user -Password $pw
            }
            return @{ ok = $true }
        }
        'apply_lean' {
            $script = [string]$req.script
            $data = [string]$req.data
            $dir = 'C:\ProgramData\Guesthouse\Lean'
            New-Item -ItemType Directory -Force -Path $dir | Out-Null
            # SYSTEM runs the script written here. A folder someone else made first, or a link in its
            # place, is not Guesthouse's: nothing is written to it and nothing is run from it.
            $leanOwner = (Get-Acl -LiteralPath $dir).GetOwner([Security.Principal.SecurityIdentifier]).Value
            if (((Get-Item -LiteralPath $dir -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) -or
                $leanOwner -notin @('S-1-5-18', 'S-1-5-32-544')) {
                return @{ ok = $false; error = 'C:\ProgramData\Guesthouse\Lean is not Guesthouse''s own folder. Remove it as an administrator.' }
            }
            $dataFile = Join-Path $dir 'lean.json'
            $statusFile = Join-Path $dir 'lean-status.log'
            Remove-Item -LiteralPath $statusFile -ErrorAction SilentlyContinue
            Set-Content -Path $dataFile -Value $data -Encoding UTF8
            $ps = Join-Path $dir 'lean.ps1'
            Set-Content -Path $ps -Value $script -Encoding UTF8
            & powershell -NoProfile -ExecutionPolicy Bypass -File $ps -Data $dataFile -Status $statusFile | Out-Null
            $out = if (Test-Path $statusFile) { [IO.File]::ReadAllText($statusFile) } else { '' }
            return @{ ok = $true; output = $out }
        }
        'set_scan_exclusions' {
            $folders = @($req.folders)
            $current = @((Get-MpPreference -ErrorAction SilentlyContinue).ExclusionPath)
            foreach ($old in $current) { if ($old) { Remove-MpPreference -ExclusionPath $old -ErrorAction SilentlyContinue } }
            foreach ($f in $folders) { if ($f) { Add-MpPreference -ExclusionPath ([string]$f) -ErrorAction Stop } }
            return @{ ok = $true }
        }
        'list_scan_exclusions' {
            $current = @((Get-MpPreference -ErrorAction SilentlyContinue).ExclusionPath | Where-Object { $_ })
            return @{ ok = $true; folders = $current }
        }
        default { return @{ ok = $false; error = "Unknown operation: $op" } }
    }
}

if ($GpuBusy) {
    try {
        $percent = Get-GuestGpuPercent
        if ($null -eq $percent) { 'Unavailable'; exit 1 }
        '{0:F2}%' -f $percent
    } finally { if ('GhKosmGpu' -as [type]) { [GhKosmGpu]::Close() } }
    exit 0
}

New-Item -ItemType Directory -Force -Path $dropRoot | Out-Null
Write-AgentLog 'agent starting'
while ($true) {
    $stream = $null
    try {
        $stream = [GhVioPort]::OpenAny(@($portName, $kosmPortName))
        try { [GhVioPort]::GrantSessionPorts() } catch { Write-AgentLog 'Session port grant failed' }
        $pending = New-Object 'System.Collections.Generic.List[byte]'
        Write-AgentLog 'port opened'
        while ($true) {
            $line = [GhVioPort]::ReadLine($stream, $pending, 500)
            if (-not $line.Trim()) { continue }
            $obj = $null
            $resp = try {
                $obj = ConvertFrom-Json $line
                Handle-Request $obj
            } catch {
                @{ ok = $false; error = $_.Exception.Message }
            }
            if ($null -ne $obj.sync_id) { $resp['sync_id'] = $obj.sync_id }
            [GhVioPort]::WriteLine($stream, (ConvertTo-Json $resp -Depth 6 -Compress))
        }
    } catch {
        Write-AgentLog ("port loop error: " + $_.Exception.Message)
        Start-Sleep -Seconds 1
    } finally {
        if ($stream) { try { $stream.Dispose() } catch {} }
    }
}
"#
);

pub const LINUX_SERVICE: &str = "\
[Unit]
Description=Guesthouse virtio-serial guest agent
After=systemd-udev-settle.service

[Service]
Type=simple
ExecStart=/usr/bin/python3 /usr/local/sbin/guesthouse-guest-agent.py
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
";

/// Also in the Linux driver package, whose `install.sh` puts it in place of an older one.
pub const LINUX_AGENT_SCRIPT: &str = include_str!("guesthouse-guest-agent.py");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_install_waits_for_retirement_and_checks_the_new_instance() {
        let steps = [
            "$prior.Stop(0)",
            "while ($prior.State -eq 4 -or $prior.GetInstances(0).Count)",
            "throw 'Previous helper did not stop'",
            "[IO.File]::Replace($new, $dst, $old)",
            "Register-ScheduledTask",
            "$installed.Run($null)",
            "while ($installed.State -ne 4 -or !$installed.GetInstances(0).Count)",
            "throw 'Helper task did not start'",
            "throw 'Helper task exited during startup'",
            "[IO.File]::Replace($old, $dst, $new)",
            "'guesthouse: agent installed ok'",
        ];
        let mut tail = WIN_INSTALL_SCRIPT;
        for step in steps {
            tail = tail.split_once(step).unwrap_or_else(|| panic!("missing step {step}")).1;
        }
    }

    #[test]
    fn windows_install_rejects_an_early_exit_before_discarding_the_backup() {
        let (_, start) = WIN_INSTALL_SCRIPT.split_once("$watch.Restart()").unwrap();
        let (monitor, rollback) = start.split_once("} catch {").unwrap();
        assert!(monitor.contains("$installed.State -ne 4 -or !$installed.GetInstances(0).Count"));
        assert!(monitor.contains("'guesthouse: agent failed startup-' + $installed.LastTaskResult"));
        assert!(monitor.contains("GetLastWriteTimeUtc($log) -ne $before"));
        assert!(monitor.contains(r"^\[.+\] agent starting$"));
        assert!(monitor.contains("$watch.Elapsed.TotalSeconds -lt 10"));
        let (restore, success) = rollback.split_once("finally { [IO.File]::Delete($new) }").unwrap();
        assert!(restore.contains("Replace($old, $dst, $new)") && restore.contains("Move($old, $dst)"));
        assert!(restore.contains("Start-ScheduledTask") && restore.contains("throw"));
        assert!(success.contains("[IO.File]::Delete($old)"));
    }

    #[test]
    fn the_agents_folder_is_locked_before_anything_is_copied_into_it() {
        // Users may add files and folders to a new folder under ProgramData; SYSTEM runs this one's.
        let lock = WIN_INSTALL_SCRIPT.find("icacls.exe $dir /inheritance:r").expect("the folder is locked");
        assert!(lock > WIN_INSTALL_SCRIPT.find("New-Item -ItemType Directory").unwrap());
        assert!(lock < WIN_INSTALL_SCRIPT.find("Copy-Item").unwrap());
        for rule in ["'*S-1-5-18:(OI)(CI)F'", "'*S-1-5-32-544:(OI)(CI)F'", "'*S-1-5-32-545:(OI)(CI)RX'"] {
            assert!(WIN_INSTALL_SCRIPT.contains(rule), "{rule}");
            assert!(WIN_LOCK_FOLDER.contains(rule), "{rule}");
        }
        assert!(WIN_INSTALL_SCRIPT.contains(WIN_LOCK_FOLDER));
    }

    #[test]
    fn lean_scripts_are_never_written_to_a_folder_someone_else_made() {
        // apply_lean writes a script and runs it as SYSTEM. The check comes before both.
        let lean = WIN_AGENT_SCRIPT
            .split("'apply_lean' {")
            .nth(1)
            .unwrap()
            .split("'set_scan_exclusions' {")
            .next()
            .unwrap();
        let check =
            lean.find("$leanOwner -notin @('S-1-5-18', 'S-1-5-32-544')").expect("the owner is checked");
        assert!(lean.contains("[IO.FileAttributes]::ReparsePoint"), "a link is refused too");
        assert!(check < lean.find("Set-Content -Path $dataFile").unwrap());
        assert!(check < lean.find("Set-Content -Path $ps").unwrap());
        assert!(check < lean.find("& powershell").unwrap());
    }

    #[test]
    fn windows_logs_are_plain_strings_and_read_while_they_are_written() {
        let logs = WIN_AGENT_SCRIPT.split("'logs' {").nth(1).unwrap().split("'report' {").next().unwrap();
        assert!(logs.contains("[IO.File]::Open($p, 'Open', 'Read', 'ReadWrite')"));
        assert!(logs.contains("text = [string]$txt"));
        assert!(!logs.contains("Get-Content -Raw"));
    }

    #[test]
    fn windows_agent_falls_back_to_kosm_stream_devices_and_handles_idle_eof() {
        assert!(WIN_AGENT_SCRIPT.contains(r"$kosmPortName = '\\.\KosmAgent'"));
        assert!(WIN_AGENT_SCRIPT.contains("[GhVioPort]::OpenAny(@($portName, $kosmPortName))"));
        let grants = WIN_AGENT_SCRIPT
            .split("void GrantSessionPorts()")
            .nth(1)
            .unwrap()
            .split("public static FileStream")
            .next()
            .unwrap();
        assert!(grants.contains(r#"new string[] { "KosmClipboard", "KosmApps", "KosmVdec" }"#));
        assert!(!grants.contains("KosmAgent"));
        let read_line = WIN_AGENT_SCRIPT
            .split("public static string ReadLine(")
            .nth(1)
            .unwrap()
            .split("public static void WriteLine(")
            .next()
            .unwrap();
        assert!(read_line.contains("pending.Clear();"));
        assert!(read_line.contains("Thread.Sleep(100);"));
        assert!(!read_line.contains("virtio-serial port closed"));
    }

    #[test]
    fn the_lock_script_asks_windows_for_the_sessions_and_changes_nothing() {
        // Its answers are the ones `power` reads, and a session with nobody in it is not locked.
        assert!(WIN_LOCK_SCRIPT.contains("{ 'guesthouse: locked' } else { 'guesthouse: not locked' }"));
        assert!(WIN_LOCK_SCRIPT.contains("Marshal.ReadInt16(data, 86) != 0"));
        assert!(WIN_LOCK_SCRIPT.contains("$flags -contains 0 -and $flags -notcontains 1"));
        // LogonUI is there as well while Windows shows which program holds a shutdown up.
        assert!(!WIN_LOCK_SCRIPT.contains("LogonUI"));
        for word in ["shutdown", "Stop-", "Set-", "Remove-", "logoff"] {
            assert!(!WIN_LOCK_SCRIPT.contains(word), "{word}");
        }
    }
}
