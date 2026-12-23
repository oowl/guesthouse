# Sent by the host through the agent at the end of an install, with the account's name in place of the
# mark and two lines above this: $expected, how many driver files it sent, and $store_folder, the folder
# they went to. Says "all there", or what is missing, first what the rest can follow from.
$missing = @()
$toolsSetup = "$(Get-Content -LiteralPath 'C:\ProgramData\Guesthouse\tools-setup.txt' -TotalCount 1 -ErrorAction SilentlyContinue)".Trim()
if (-not $toolsSetup) {
    $missing += "Guesthouse Tools' setup: setup.ps1 said nothing of it"
} elseif ($toolsSetup.StartsWith('FAILED: ')) {
    $missing += $toolsSetup.Substring('FAILED: '.Length)
}

$store = "C:\Windows\System32\HostDriverStore\FileRepository\$store_folder"
$files = @(Get-ChildItem -LiteralPath $store -Recurse -File -Force -ErrorAction SilentlyContinue).Count
if ($files -ne $expected) { $missing += "driver files: $files of $expected" }

# bcdedit's names are the same in every language.
if (-not (@(& bcdedit.exe /enum '{current}') -match '^highestmode\s+Yes')) { $missing += 'the largest screen mode' }

# The names NVIDIA's Vulkan takes a display by.
$adapters = Get-ChildItem -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\Video' -ErrorAction SilentlyContinue |
    ForEach-Object { Get-ItemProperty -LiteralPath (Join-Path $_.PSPath '0000') -Name DriverDesc -ErrorAction SilentlyContinue }
if (-not (@($adapters.DriverDesc) -match 'RDPUDD Chained DD|Guesthouse Display')) { $missing += "the display's name for Vulkan" }

$agentStarts = (Get-Service -Name 'GuesthouseAgent' -ErrorAction SilentlyContinue).StartType -eq 'Automatic' -or
    (Get-ScheduledTask -TaskName 'gpupv-agent' -ErrorAction SilentlyContinue)
if (-not $agentStarts) { $missing += "the agent's start with Windows" }

$runs = (Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run' -Name GuesthouseSession -ErrorAction SilentlyContinue).GuesthouseSession
if ("$runs" -notmatch '\A"([^"]+)"' -or -not (Test-Path -LiteralPath $Matches[1] -PathType Leaf)) {
    $missing += "the session's helper"
}

# By number, as the group's name changes with Windows' language.
$user = '@USER@'
$administrators = 'S-1-5-32-544'
try {
    $account = (Get-LocalUser -Name $user -ErrorAction Stop).SID.Value
    $members = @(Get-LocalGroupMember -SID $administrators -ErrorAction Stop | ForEach-Object { $_.SID.Value })
    if (-not $account -or $members -notcontains $account) { $missing += "administrator rights for $user" }
} catch {
    $missing += "administrator rights for ${user}: $($_.Exception.Message)"
}

# The folder for results, and what each start of the display needs.
$needed = @(
    'C:\ProgramData\Guesthouse\cap'
    'C:\Program Files\Guesthouse\setmode.ps1'
    'C:\Program Files\Guesthouse\console.ps1'
)
$missing += @($needed | Where-Object { -not (Test-Path -LiteralPath $_) })

if ($missing.Count -eq 0) { 'all there' } else { $missing -join ', ' }
