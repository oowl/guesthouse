//! setmode.ps1, with a stand-in for the class that asks Windows about its displays, and
//! install-take-over.ps1, whose size console.ps1 takes over at.

use crate::{Scratch, guest_script, quote, run, shell};
use std::fs;

const VGA: &str = r"PCI\VEN_1234&DEV_1111&SUBSYS_11001AF4&REV_02";

/// Runs setmode.ps1 where Windows has these displays, each `NAME|FLAGS|ID|MONITOR'S ID`, and the basic
/// one these modes, each `WIDTH HEIGHT BITS RATE`, the first of them its own now.
fn sets(displays: &[String], modes: &[&str]) -> Vec<String> {
    let class = r#"
using System; using System.Linq;
namespace Guesthouse {
    public class Device { public string Name, Id; public int Flags; }
    public class Mode { public int Width, Height, Bits, Rate; }
    public static class BasicScreen {
        public static string[] Displays; public static Mode[] All; public static Mode Now;
        public static void Fill(string[] displays, string[] modes) {
            Displays = displays;
            All = modes.Select(m => m.Split(' ').Select(int.Parse).ToArray())
                .Select(n => new Mode { Width = n[0], Height = n[1], Bits = n[2], Rate = n[3] }).ToArray();
            Now = All.FirstOrDefault();
        }
        public static Device[] Devices(string display) {
            var all = Displays.Select(d => d.Split('|'));
            if (display == "") return all.Select(d => new Device { Name = d[0], Flags = int.Parse(d[1]), Id = d[2] }).ToArray();
            return all.Where(d => d[0] == display && d[3] != "").Select(d => new Device { Name = d[0] + "\\Monitor0", Flags = 0, Id = d[3] }).ToArray();
        }
        public static Mode[] Modes(string display) { return All; }
        public static Mode Current(string display) { return Now; }
        public static int SetSize(string display, int width, int height) {
            Console.WriteLine("SetSize " + display + " " + width + " " + height);
            Now = All.First(m => m.Width == width && m.Height == height);
            return 0;
        }
    }
}"#;
    let list = |all: Vec<String>| all.iter().map(|one| format!("'{one}'")).collect::<Vec<_>>().join(", ");
    let modes = modes.iter().map(|mode| (*mode).to_owned()).collect();
    let said = run(
        shell().unwrap(),
        &format!(
            "Add-Type -TypeDefinition @'{class}\n'@\n[Guesthouse.BasicScreen]::Fill(@({}), @({}))\n& {}",
            list(displays.to_vec()),
            list(modes),
            quote(&guest_script("setmode.ps1"))
        ),
    );
    assert!(said.code == Some(0) && said.stderr.is_empty(), "{said}");
    said.lines().into_iter().map(str::to_owned).collect()
}

#[test]
fn the_vga_gets_its_largest_mode_and_no_other_screen_is_touched() {
    if shell().is_none() {
        return;
    }
    let modes = ["800 600 32 60", "2560 1440 16 75", "2560 1440 32 60", "3000 1000 32 60"];
    let vga = format!("D1|5|{VGA}|MONITOR\\Default_Monitor\\x");
    let real = r"D2|1|PCI\VEN_10DE&DEV_2684&SUBSYS_1|MONITOR\DEL4141\y".to_owned();
    assert_eq!(
        sets(&[real.clone(), vga.clone()], &modes),
        ["800x600 before, of 4 modes", "SetSize D1 2560 1440", "set 2560x1440: 0", "2560x1440 at 75 Hz now"]
    );
    assert_eq!(
        sets(std::slice::from_ref(&vga), &["2560 1440 32 60", "800 600 32 60"]).len(),
        2,
        "it has it already"
    );

    let ours = r"D3|0|Root\GuesthouseDisplay|MONITOR\GHS0001\z".to_owned();
    let left = sets(&[vga.clone(), ours], &modes);
    assert_eq!(left, ["the display driver's display is there, and the app sizes it: left alone"]);
    let none = ["QEMU's VGA shows no part of the desktop: nothing to set"];
    assert_eq!(sets(&[real], &modes), none);
    assert_eq!(sets(&[vga.replace("|5|", "|0|")], &modes), none, "not on the desktop");
}

/// The size is left for console.ps1, which says the take-over's line and then setmode's on one.
#[test]
fn the_size_an_install_leaves_is_the_consoles() {
    let Some(shell) = shell() else { return };
    let guest = Scratch::new();
    let folders = format!(
        "$env:ProgramFiles = {}\n$env:ProgramData = {}",
        quote(&guest.path("pf")),
        quote(&guest.path("pd"))
    );
    let install = guest_script("../drivers/windows-display/setup/install-take-over.ps1");
    let task =
        "function Unregister-ScheduledTask($TaskName, [bool]$Confirm, $ErrorAction) { \"gone $TaskName\" }";
    let left = guest.path("pd").join("Guesthouse").join("take-over.txt");
    for size in ["1920 1080 144", "2560 1440 120"] {
        let said = run(
            shell,
            &format!("$ErrorActionPreference = 'Stop'\n{folders}\n{task}\n& {} {size}", quote(&install)),
        );
        assert!(said.stderr.is_empty() && said.lines()[0] == "gone guesthouse-display", "{said}");
        assert_eq!(said.lines().len(), 2, "one line of its own{said}");
        assert_eq!(fs::read_to_string(&left).unwrap().trim_end(), size);
    }
    let programs = guest.path("pf").join("Guesthouse");
    fs::create_dir_all(programs.join("idd")).unwrap();
    let console = format!("{folders}\n& {}", quote(&guest_script("console.ps1")));
    fs::write(programs.join("setmode.ps1"), "'a'; 'b'").unwrap();
    assert_eq!(run(shell, &console).lines(), ["setmode: a; b"], "no display driver");
    fs::write(programs.join("idd").join("take-over-display.ps1"), "\"over $args\"").unwrap();
    assert_eq!(run(shell, &console).lines(), ["over 2560 1440 120", "setmode: a; b"]);
    for no_size in ["", "2560 1440", "2560 1440 120; calc", "x"] {
        fs::write(&left, no_size).unwrap();
        assert_eq!(run(shell, &console).lines(), ["setmode: a; b"], "{no_size}");
    }
}
