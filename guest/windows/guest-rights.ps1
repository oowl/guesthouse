# Keeps Guesthouse's folders in a Windows guest SYSTEM's and administrators' alone. SYSTEM runs what is in
# them, so whoever could change a file there would have SYSTEM's rights. It puts that right from
# any state, one where somebody planted links to other files among them.
#
# The host sends it through the agent at every start, before anything else, and setup.ps1 runs it from
# the install disc. Both load logon-secret.ps1 before it, for Move-LeftPassword. It has 60 seconds.
#
# In each folder SYSTEM and administrators may do everything and users may read and run. The agent's
# token and the keys of the viewer's helpers are for the first two only. Accounts go by number, as
# their names change with Windows' language: in the rules' own letters SY is SYSTEM (S-1-5-18), BA
# administrators (S-1-5-32-544) and BU users (S-1-5-32-545).
#
# For a Windows on a drive of the PC, which also starts the PC itself, the host puts $alsoStartsPc before
# this and not logon-secret.ps1. Then only Guesthouse's two folders are looked after: not C:\gpupv, the
# answer file or the sign-in, which are that Windows' own.
#
# Windows PowerShell 5.1 runs this. Only ASCII, and nothing newer than 5.1.
$folderRules = 'O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)'
$keysRules = 'O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)'
$tokenRules = 'O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)'
# None of its own: only what the folder above passes on, which reads back as the second list.
$insideRules = 'O:BAD:'
$passedOn = @{
    $folderRules = @('(A;{0}ID;FA;;;SY)', '(A;{0}ID;FA;;;BA)', '(A;{0}ID;0x1200a9;;;BU)')
    $keysRules   = @('(A;{0}ID;FA;;;SY)', '(A;{0}ID;FA;;;BA)')
}

# Something's rules, split up: its owner, whether it takes any from above, and the single ones.
function Read-Rules([string]$Text) {
    $parts = [regex]::Match($Text, '^(?:O:(?<owner>.*?))?(?:G:.*?)?(?:D:(?<flags>[A-Z]*)(?<list>(?:\([^()]*\))*))?(?:S:.*)?$')
    [pscustomobject]@{
        Owner  = $parts.Groups['owner'].Value
        Closed = $parts.Groups['flags'].Value.Contains('P')
        List   = @([regex]::Matches($parts.Groups['list'].Value, '\([^()]*\)') | ForEach-Object { $_.Value } | Sort-Object)
    }
}

function Test-SameList($Left, $Right) { (@($Left) -join '') -eq (@($Right | Sort-Object) -join '') }

# Whether something with rules of its own has exactly these.
function Test-HasRules([string]$Path, [string]$Rules) {
    $has = Read-Rules (Get-Acl -LiteralPath $Path -ErrorAction Stop).Sddl
    $wanted = Read-Rules $Rules
    $has.Closed -and 'BA', 'SY' -contains $has.Owner -and (Test-SameList $has.List $wanted.List)
}

# Whether something inside a folder with these rules has what the folder passes on and nothing else.
function Test-HasPassedOn($Item, [string]$FolderRules) {
    $has = Read-Rules (Get-Acl -LiteralPath $Item.FullName -ErrorAction Stop).Sddl
    $spread = if ($Item -is [IO.DirectoryInfo]) { 'OICI' } else { '' }
    $wanted = @($passedOn[$FolderRules] | ForEach-Object { $_ -f $spread })
    -not $has.Closed -and 'BA', 'SY' -contains $has.Owner -and (Test-SameList $has.List $wanted)
}

function Set-Rules([string]$Path, [string]$Rules) {
    $acl = Get-Acl -LiteralPath $Path -ErrorAction Stop
    $acl.SetSecurityDescriptorSddlForm($Rules, 'Owner, Access')
    Set-Acl -LiteralPath $Path -AclObject $acl -ErrorAction Stop
}

# One of Windows' own programs, whose words don't matter here.
function Invoke-Quietly([string]$Tool, [string[]]$Words) {
    $ErrorActionPreference = 'Continue'
    try { & $Tool @Words 2>&1 | Out-Null } catch { }
}

# ---- Links ----

# A link to another place, or a second name of a file that is also somewhere else. Rules set on either
# end up on a file that isn't Guesthouse's.
function Test-IsLink($Item) {
    [bool]($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $Item.LinkType -eq 'HardLink'
}

# Takes the link away and leaves what it leads to.
function Remove-Link($Item) {
    try {
        if ($Item -is [IO.DirectoryInfo]) { [IO.Directory]::Delete($Item.FullName) } else {
            if ($Item.IsReadOnly) { $Item.IsReadOnly = $false }
            [IO.File]::Delete($Item.FullName)
        }
        "took away the link $($Item.FullName)"
    } catch { "the link $($Item.FullName) can't be taken away: $($_.Exception.InnerException.Message)" }
}

# The token under a second name gets a file of its own instead: the host can't give the guest another
# token, so without one nothing reaches the guest any more.
function Split-Token($Item) {
    try {
        $token = [IO.File]::ReadAllBytes($Item.FullName)
        $own = $Item.FullName + '.own'
        # A new one, as the name may be a planted link too.
        [IO.File]::Delete($own)
        [IO.File]::Open($own, 'CreateNew', 'Write', 'None').Dispose()
        Set-Rules $own $tokenRules
        $stream = [IO.File]::Open($own, 'Open', 'Write', 'None')
        try { $stream.Write($token, 0, $token.Length); $stream.Flush($true) } finally { $stream.Dispose() }
        [IO.File]::Delete($Item.FullName)
        [IO.File]::Move($own, $Item.FullName)
        "gave $($Item.FullName) a file of its own"
    } catch { "$($Item.FullName) has a second name: $($_.Exception.Message)" }
}

function Get-Inside([string]$Folder) { @(Get-ChildItem -LiteralPath $Folder -Force -ErrorAction Stop) }

# Every link in the tree, going into none. A folder that can't be read yet is looked at again once it has
# its rules.
function Remove-Links([string]$Folder, [bool]$IsTop) {
    try { $inside = Get-Inside $Folder } catch { return }
    foreach ($item in $inside) {
        if ($IsTop -and $item.Name -eq 'token.txt' -and $item.LinkType -eq 'HardLink') { Split-Token $item; continue }
        if (Test-IsLink $item) { Remove-Link $item } elseif ($item -is [IO.DirectoryInfo]) { Remove-Links $item.FullName $false }
    }
}

# ---- Rules ----

# The token, and the copy of it a move from an older folder writes first, by any ending.
function Test-IsToken($Item) { $Item -isnot [IO.DirectoryInfo] -and $Item.Name -like 'token.txt*' }
function Test-IsKeys($Item) { $Item -is [IO.DirectoryInfo] -and $Item.Name -eq 'keys' }

# Everything in a folder, level by level, so that each has the right rules above it by its turn.
function Set-RulesInside([string]$Folder, [string]$FolderRules, [bool]$IsTop) {
    foreach ($item in Get-Inside $Folder) {
        if ($IsTop -and ((Test-IsToken $item) -or (Test-IsKeys $item))) { continue }
        # Put there since the first look.
        if (Test-IsLink $item) { Remove-Link $item; continue }
        $isFolder = $item -is [IO.DirectoryInfo]
        try {
            if (-not (Test-HasPassedOn $item $FolderRules)) { Set-Rules $item.FullName $insideRules }
        } catch {
            # Gone in the meantime, as a log may be.
            if (-not (Test-Path -LiteralPath $item.FullName)) { continue }
            if (-not $isFolder) {
                try {
                    [IO.File]::Delete($item.FullName)
                    "took away $($item.FullName), whose rules can't be changed"
                } catch { "$($item.FullName) keeps its rules and can't be taken away: $($_.Exception.InnerException.Message)" }
                continue
            }
            # Someone's own folder that shuts SYSTEM out is taken over first.
            Invoke-Quietly 'takeown.exe' @('/F', $item.FullName, '/A')
            Invoke-Quietly 'icacls.exe' @($item.FullName, '/reset')
            try { Set-Rules $item.FullName $insideRules } catch {
                "$($item.FullName) keeps its rules: $($_.Exception.Message)"
                continue
            }
        }
        if ($isFolder) {
            try { Set-RulesInside $item.FullName $FolderRules $false } catch { "$($item.FullName) can't be read: $($_.Exception.Message)" }
        }
    }
}

# The token and the keys, which no other account may read.
function Set-SecretRules([string]$Folder) {
    foreach ($item in Get-Inside $Folder) {
        if (Test-IsLink $item) { continue }
        if (Test-IsToken $item) {
            if (-not (Test-HasRules $item.FullName $tokenRules)) { Set-Rules $item.FullName $tokenRules }
        } elseif (Test-IsKeys $item) {
            if (-not (Test-HasRules $item.FullName $keysRules)) { Set-Rules $item.FullName $keysRules }
            Set-RulesInside $item.FullName $keysRules $false
        }
    }
}

function Protect-Folder([string]$Folder) {
    $item = Get-Item -LiteralPath $Folder -Force -ErrorAction SilentlyContinue
    if ($item -and (Test-IsLink $item)) { Remove-Link $item }
    [void][IO.Directory]::CreateDirectory($Folder)
    Remove-Links $Folder $true
    # The secrets get theirs first, as the folder's rules reach everything in it that has none of its own.
    # That they can't be set must not leave the folder open, so it is tried again at the end.
    try { Set-SecretRules $Folder } catch { }
    if (-not (Test-HasRules $Folder $folderRules)) { Set-Rules $Folder $folderRules }
    Set-RulesInside $Folder $folderRules $true
    Set-SecretRules $Folder
}

# ---- All of it, each on its own ----

$programs = Join-Path $env:ProgramFiles 'Guesthouse'
$data = Join-Path $env:ProgramData 'Guesthouse'
$folders = @($programs, $data)
# Of guests from before 0.18, which guest-tools.ps1 moves out of it.
if (-not $alsoStartsPc -and (Test-Path -LiteralPath 'C:\gpupv')) { $folders += 'C:\gpupv' }
foreach ($folder in $folders) {
    try {
        Protect-Folder $folder
        "${folder}: SYSTEM and administrators only"
    } catch { "${folder}: $($_.Exception.Message)" }
}

# Where results and the console's log go.
try { [void][IO.Directory]::CreateDirectory((Join-Path $data 'cap')) } catch { "cap: $($_.Exception.Message)" }

if ($alsoStartsPc) { return }

# Windows setup's own copy of the answer file has the account's password in it. Setup still reads it
# until the first sign-in is through.
try {
    $answers = Join-Path $env:windir 'Panther\unattend.xml'
    $setup = Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\Setup' -ErrorAction Stop
    if ($setup.SystemSetupInProgress -eq 0 -and $setup.OOBEInProgress -eq 0 -and (Test-Path -LiteralPath $answers)) {
        Remove-Item -LiteralPath $answers -Force -ErrorAction Stop
        'took away the answer file'
    }
} catch { "the answer file: $($_.Exception.Message)" }

try {
    "sign-in password: $(Move-LeftPassword 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon')"
} catch { "sign-in password: $($_.Exception.Message)" }
