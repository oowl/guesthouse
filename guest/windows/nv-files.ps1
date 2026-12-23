# Copies the driver's files to where a normal install puts them, so programs find them by name. The
# app sends the list. A file already there stays unless this one is newer: the file version decides,
# then the date.
# Usage: nv-files.ps1 LIST [-StoreFolder NAME] [-Check | -Compare -Driver VERSION]
# The files are taken from the driver's folder in the host driver store: NVIDIA's unless another is named.
# -StoreRoot is for the tests, which give a folder that stands in for the store.
# With -Check nothing is copied: it says how many files a run would copy or fail on, as "to place N".
# With -Compare nothing is copied either, for a Windows whose files are its own to keep: it names each
# file that isn't there or isn't the one the driver VERSION would put there, and says how many as
# "differs N". A newer file counts too, as it is another driver's.
param(
    [Parameter(Mandatory)][string]$List,
    [string]$StoreFolder = 'nv_dispi.inf_amd64_gpupv',
    [switch]$Check,
    [switch]$Compare,
    [version]$Driver = '0.0',
    [string]$StoreRoot = 'C:\Windows\System32\HostDriverStore\FileRepository'
)
$store = Join-Path $StoreRoot $StoreFolder

function Test-Newer($source, $target) {
    if (-not (Test-Path -LiteralPath $target)) { return $true }
    $new = Get-Item -LiteralPath $source
    $old = Get-Item -LiteralPath $target
    if ($target -match '\.(dll|exe)$') {
        $newVersion = $new.VersionInfo.FileVersionRaw
        $oldVersion = $old.VersionInfo.FileVersionRaw
        if ($newVersion -ne $oldVersion) { return $newVersion -gt $oldVersion }
    }
    return $new.LastWriteTimeUtc -gt $old.LastWriteTimeUtc
}

# What tells one build of a file from another: its version and its size. Nothing for a file that isn't there.
function Get-Build($path) {
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    $file = Get-Item -LiteralPath $path -Force
    [pscustomobject]@{ Version = $file.VersionInfo.FileVersionRaw; Length = $file.Length }
}

# How the file in Windows ($there) is not the driver's own ($own), or nothing if it is. A file with a
# version that isn't the driver's is one other programs bring as well, as the Vulkan loader is, and
# there a newer one is right: the driver's own installer leaves it. Without the driver's copy to look
# at, being there is enough.
function Get-Difference($own, $there, $driver) {
    if (-not $there) { return 'missing' }
    if (-not $own) { return }
    if ($own.Version -ne $driver -and $there.Version -gt $own.Version) { return }
    if ($there.Version -ne $own.Version -or $there.Length -ne $own.Length) { 'other' }
}

# A file a program has loaded can't be written over, but it can be renamed. So what is there is moved
# aside first, and put back if the copy fails. Copies moved aside earlier go once nothing has them loaded.
function Copy-Over($source, $target) {
    $old = (Split-Path -Leaf $target) + '.*.old'
    Get-ChildItem -LiteralPath (Split-Path $target) -Filter $old -ErrorAction SilentlyContinue |
        Remove-Item -Force -ErrorAction SilentlyContinue
    $aside = $null
    if (Test-Path -LiteralPath $target) {
        $aside = "$target.$([DateTime]::UtcNow.Ticks).old"
        Move-Item -LiteralPath $target -Destination $aside -Force -ErrorAction Stop
    }
    try {
        Copy-Item -LiteralPath $source -Destination $target -Force -ErrorAction Stop
    } catch {
        if ($aside) { Move-Item -LiteralPath $aside -Destination $target -Force -ErrorAction SilentlyContinue }
        throw
    }
}

if ($Compare) {
    $differs = 0
    foreach ($line in Get-Content -LiteralPath $List) {
        $folder, $name, $target = $line -split "`t"
        $path = Join-Path (Join-Path $env:windir $folder) $target
        $how = Get-Difference (Get-Build (Join-Path $store $name)) (Get-Build $path) $Driver
        if ($how) { $differs++; "$how $folder\$target" }
    }
    "differs $differs"
    return
}

$copied = 0
$kept = 0
$failed = 0
foreach ($line in Get-Content -LiteralPath $List) {
    $folder, $name, $target = $line -split "`t"
    $source = Join-Path $store $name
    $path = Join-Path (Join-Path $env:windir $folder) $target
    try {
        if ($Check) {
            if (Test-Newer $source $path) { $copied++ }
        } elseif (Test-Newer $source $path) {
            Copy-Over $source $path
            $copied++
            "copied $folder\$target from $name"
        } else {
            $kept++
            "kept $folder\$target"
        }
    } catch {
        if ($Check) {
            $copied++
        } else {
            $failed++
            "FAILED $folder\$target from ${name}: $($_.Exception.Message)"
        }
    }
}
if ($Check) { "to place $copied" } else { "copied $copied, kept $kept, failed $failed" }
