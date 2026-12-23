# Sent by the host through the agent, with $request set above it: 'WIDTH HEIGHT HZ MODES', MODES being the
# display driver's own list, WxHxHZ joined by commas, or nothing. Asks the window size's helper in the
# user's session to put the screen in that size, and says "answer " and what it said last.
#
# Where Windows doesn't offer the size yet, the helper answers with the list the driver has to be given,
# which only an administrator may do. The helper runs as the user, so its list is checked before it goes
# to the driver. In a scope of its own, as an older guest's agent runs this among its own names.
& {
    . 'C:\Program Files\Guesthouse\session.ps1'
    . 'C:\Program Files\Guesthouse\helper-link.ps1'

    # The driver's control device, by the contract in vdd_control_ioctl.h. The agent's process lives on
    # and keeps its types, so one that does something else needs another name.
    $source = @'
using System;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;
namespace Guesthouse {
    public static class DisplayDriverCommandV1 {
        const uint PresentOnly = 0, Done = 0, ListGrew = 0x1A;
        const uint ReadAndWrite = 0xC0000000, SharedReadWrite = 3, OpenExisting = 3;
        const uint CommandCode = 0x22A000;

        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        static extern uint CM_Get_Device_Interface_List_SizeW(out uint letters, ref Guid kind, string device, uint flags);
        [DllImport("cfgmgr32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        static extern uint CM_Get_Device_Interface_ListW(ref Guid kind, string device, [Out] char[] list, uint letters, uint flags);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        static extern SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr security, uint how, uint flags, IntPtr template);
        [DllImport("kernel32.dll", ExactSpelling = true, SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        static extern bool DeviceIoControl(SafeFileHandle device, uint code, byte[] input, int inputBytes, IntPtr output, int outputBytes, out int returned, IntPtr overlapped);

        // The first path of the device, or null where the driver isn't there.
        static string Path() {
            Guid kind = new Guid("DA9F8C2B-7E4F-49A1-9D4E-6F2B0E1A0C4D");
            for (int attempt = 0; attempt < 3; attempt++) {
                uint letters;
                if (CM_Get_Device_Interface_List_SizeW(out letters, ref kind, null, PresentOnly) != Done || letters < 2) return null;
                char[] list = new char[letters];
                uint result = CM_Get_Device_Interface_ListW(ref kind, null, list, letters, PresentOnly);
                if (result == ListGrew) continue;
                if (result != Done) return null;
                int end = Array.IndexOf(list, '\0');
                return end > 0 ? new string(list, 0, end) : null;
            }
            return null;
        }

        // "sent", or why it wasn't.
        public static string Send(string command) {
            string path = Path();
            if (path == null) return "not given: no control device";
            using (SafeFileHandle device = CreateFileW(path, ReadAndWrite, SharedReadWrite, IntPtr.Zero, OpenExisting, 0, IntPtr.Zero)) {
                if (device.IsInvalid) return "not given: the control device couldn't be opened (" + Marshal.GetLastWin32Error() + ")";
                byte[] input = Encoding.Unicode.GetBytes(command + "\0");
                int returned;
                if (!DeviceIoControl(device, CommandCode, input, input.Length, IntPtr.Zero, 0, out returned, IntPtr.Zero))
                    return "not given: the driver refused them (" + Marshal.GetLastWin32Error() + ")";
                return "sent";
            }
        }
    }
}
'@

    function Send-DriverModes([string]$List) {
        try {
            if (-not ('Guesthouse.DisplayDriverCommandV1' -as [type])) { Add-Type -TypeDefinition $source -ErrorAction Stop }
            [Guesthouse.DisplayDriverCommandV1]::Send("SETMODES $List")
        } catch {
            "not given: $($_.Exception.Message)"
        }
    }

    # What the helper answers, or an empty text where it doesn't. The host waits 12 seconds, and two asks
    # have to end within that.
    function Read-Helper([string]$Key, [string]$Text) {
        $helper = Connect-ViewerHelper 8768 $Key 5000
        if (-not $helper) { return '' }
        try {
            if (Send-HelperText $helper "$Text`n") { return "$(Read-HelperRest $helper 4096)".Trim() }
        } finally {
            $helper.Client.Dispose()
        }
        ''
    }

    # Whether a list is the host's own with the size asked for, and at most one more: the size the screen
    # has now. Nothing but modes gets to the driver.
    function Test-HelperModes([string]$List, [string]$Asked, [string[]]$Hosts) {
        $given = @($List.Split(','))
        if ($given.Count -gt $Hosts.Count + 2 -or $given -cnotcontains $Asked) { return $false }
        foreach ($mode in $given) {
            if ($mode -cnotmatch '\A[0-9]{2,5}x[0-9]{2,5}x[0-9]{1,3}\z') { return $false }
        }
        @($given | Where-Object { $_ -cne $Asked -and $Hosts -cnotcontains $_ }).Count -le 1
    }

    $key = Get-ViewerHelperKey 'window-size'
    if (-not $key) { return }
    $said = Read-Helper $key $request
    if ($said.StartsWith('modes ', [StringComparison]::Ordinal)) {
        $list = $said.Substring('modes '.Length)
        $words = "$request".Split(' ')
        $hosts = @("$($words[3])".Split(',') | Where-Object { $_ })
        if (Test-HelperModes $list ($words[0..2] -join 'x') $hosts) {
            $sent = Send-DriverModes $list
            $said = if ($sent -ceq 'sent') { Read-Helper $key "$request listed" } else { "modes $sent" }
        } else {
            $said = 'modes not given: the helper asked for others'
        }
    }
    "answer $said"
}
