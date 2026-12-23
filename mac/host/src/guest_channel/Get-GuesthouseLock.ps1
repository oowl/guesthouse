# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
# Usage: sent by the Mac through the helper's `report` after the power button. It only reads.
# Says whether someone is signed in behind the lock screen, where Windows passes over the button.
# With somebody else at work in a session that is not locked it says no: the button is not passed over
# for certain then, and a no only means that the Mac waits.
if (-not ('GhSessionLock' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class GhSessionLock {
    [DllImport("wtsapi32.dll", CharSet = CharSet.Unicode)]
    static extern bool WTSQuerySessionInformationW(IntPtr server, int session, int what, out IntPtr data, out int bytes);
    [DllImport("wtsapi32.dll")]
    static extern void WTSFreeMemory(IntPtr memory);
    // WTSINFOEXW: the level, then on 8 bytes the session, its state, its flags (0 is locked, 1 is
    // not), the station's name in 33 characters and the user's. -1 is a session with nobody in it.
    public static int Flags(int session) {
        IntPtr data; int bytes;
        if (!WTSQuerySessionInformationW(IntPtr.Zero, session, 25, out data, out bytes)) return -1;
        try {
            bool someone = bytes > 88 && Marshal.ReadInt32(data) == 1 && Marshal.ReadInt16(data, 86) != 0;
            return someone ? Marshal.ReadInt32(data, 16) : -1;
        } finally { WTSFreeMemory(data); }
    }
}
'@
}
$flags = @(Get-Process winlogon -ErrorAction SilentlyContinue | ForEach-Object { [GhSessionLock]::Flags($_.SessionId) })
if ($flags -contains 0 -and $flags -notcontains 1) { 'guesthouse: locked' } else { 'guesthouse: not locked' }
