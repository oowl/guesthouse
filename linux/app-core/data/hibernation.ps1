# The first thing a start asks of a Windows on a drive of the PC, before anything is put in it: is
# hibernation on, and is Fast Startup? With either on, a shutdown can leave part of Windows, and of what
# it has open on the drive, in a file for the next boot, which may be on other hardware. It only reads.
#
# Says "hibernation on|off|unknown" and "fast startup on|off|unknown". The registry has the setting
# whatever this hardware can do, where powercfg would say what the VM can. Windows keeps Fast Startup's
# own switch as it was when hibernation is turned off, and it does nothing without hibernation, so
# hibernation is asked first. A hibernation file that is still there counts as hibernation on.
param(
    [string]$Control = 'HKLM:\SYSTEM\CurrentControlSet\Control',
    [string]$Drive = "$env:SystemDrive\"
)

# A switch in the registry as on, off or unknown.
function Get-Switch([string]$Key, [string]$Name) {
    $value = try { (Get-ItemProperty -LiteralPath $Key -Name $Name -ErrorAction Stop).$Name } catch { $null }
    if ($value -isnot [int]) { return 'unknown' }
    if ($value -eq 0) { 'off' } else { 'on' }
}

# Whether the file is there. It's looked for in the folder's list, as Windows holds the file itself.
function Test-HibernationFile([string]$Folder) {
    @([IO.Directory]::GetFiles($Folder, 'hiberfil.sys')).Count -gt 0
}

$hibernation = Get-Switch "$Control\Power" 'HibernateEnabled'
if ($hibernation -eq 'off') {
    $file = try { Test-HibernationFile $Drive } catch { $null }
    if ($file) { $hibernation = 'on' } elseif ($null -eq $file) { $hibernation = 'unknown' }
}
$fast = if ($hibernation -eq 'off') { 'off' } else { Get-Switch "$Control\Session Manager\Power" 'HiberbootEnabled' }
"hibernation $hibernation"
"fast startup $fast"
