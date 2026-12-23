# Puts the desktop in the largest mode of QEMU's own VGA, since Windows keeps the last size it used and
# stretches it. Runs in the user's session, by console.ps1 and by the host after it changed the basic
# screen's size. No other screen is ever touched: not the display driver's, which the app sizes, and not
# a real monitor's where this Windows starts on a real PC. What it says goes to a log.
$vga = 'PCI\VEN_1234&DEV_1111&'
$driversMonitor = 'MONITOR\GHS0001\'

# Windows' displays, by the structures of wingdi.h.
$source = @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
namespace Guesthouse {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct ScreenDevice {
        public int Size;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string Name;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Words;
        public int Flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Id;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Key;
    }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct ScreenMode {
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string Device;
        public short SpecVersion, DriverVersion, Size, DriverExtra;
        public int Fields, Left, Top, Orientation, FixedOutput;
        public short Color, Duplex, YResolution, TrueType, Collate;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string Form;
        public short LogPixels;
        public int Bits, Width, Height, DisplayFlags, Rate;
        public int IcmMethod, IcmIntent, MediaType, DitherType, Reserved1, Reserved2, PanningWidth, PanningHeight;
    }
    public static class BasicScreen {
        const int CurrentMode = -1, WidthAndHeight = 0x180000;
        const uint SaveInRegistry = 1;
        [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        static extern bool EnumDisplayDevicesW(string device, uint index, ref ScreenDevice found, uint flags);
        [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        static extern bool EnumDisplaySettingsW(string device, int index, ref ScreenMode mode);
        [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        static extern int ChangeDisplaySettingsExW(string device, ref ScreenMode mode, IntPtr window, uint flags, IntPtr more);

        // The displays, or with a display's name its monitors.
        public static ScreenDevice[] Devices(string display) {
            List<ScreenDevice> all = new List<ScreenDevice>();
            if (display == "") display = null;
            for (uint index = 0; ; index++) {
                ScreenDevice found = new ScreenDevice();
                found.Size = Marshal.SizeOf(typeof(ScreenDevice));
                if (!EnumDisplayDevicesW(display, index, ref found, 0)) return all.ToArray();
                all.Add(found);
            }
        }
        static bool Read(string display, int index, out ScreenMode mode) {
            mode = new ScreenMode();
            mode.Size = (short)Marshal.SizeOf(typeof(ScreenMode));
            return EnumDisplaySettingsW(display, index, ref mode);
        }
        public static ScreenMode Current(string display) {
            ScreenMode mode;
            Read(display, CurrentMode, out mode);
            return mode;
        }
        public static ScreenMode[] Modes(string display) {
            List<ScreenMode> all = new List<ScreenMode>();
            ScreenMode mode;
            for (int index = 0; Read(display, index, out mode); index++) all.Add(mode);
            return all.ToArray();
        }
        // Windows' answer, 0 for done.
        public static int SetSize(string display, int width, int height) {
            ScreenMode mode = new ScreenMode();
            mode.Size = (short)Marshal.SizeOf(typeof(ScreenMode));
            mode.Fields = WidthAndHeight;
            mode.Width = width;
            mode.Height = height;
            return ChangeDisplaySettingsExW(display, ref mode, IntPtr.Zero, SaveInRegistry, IntPtr.Zero);
        }
    }
}
'@
if (-not ('Guesthouse.BasicScreen' -as [type])) { Add-Type -TypeDefinition $source }

$attachedToDesktop = 1
$displays = @([Guesthouse.BasicScreen]::Devices(''))
foreach ($display in $displays) {
    foreach ($monitor in [Guesthouse.BasicScreen]::Devices($display.Name)) {
        if ("$($monitor.Id)".StartsWith($driversMonitor, [StringComparison]::OrdinalIgnoreCase)) {
            "the display driver's display is there, and the app sizes it: left alone"
            return
        }
    }
}
# By the card's ID: a real card without its driver has the VGA's name too.
$basic = $displays | Where-Object {
    ($_.Flags -band $attachedToDesktop) -and "$($_.Id)".StartsWith($vga, [StringComparison]::OrdinalIgnoreCase)
} | Select-Object -First 1
if (-not $basic) {
    "QEMU's VGA shows no part of the desktop: nothing to set"
    return
}

$modes = @([Guesthouse.BasicScreen]::Modes($basic.Name))
$now = [Guesthouse.BasicScreen]::Current($basic.Name)
"$($now.Width)x$($now.Height) before, of $($modes.Count) modes"
$largest = $modes | Sort-Object { [long]$_.Width * $_.Height }, Bits -Descending | Select-Object -First 1
if ($largest -and ($largest.Width -ne $now.Width -or $largest.Height -ne $now.Height)) {
    $result = [Guesthouse.BasicScreen]::SetSize($basic.Name, $largest.Width, $largest.Height)
    "set $($largest.Width)x$($largest.Height): $result"
    $now = [Guesthouse.BasicScreen]::Current($basic.Name)
}
"$($now.Width)x$($now.Height) at $($now.Rate) Hz now"
