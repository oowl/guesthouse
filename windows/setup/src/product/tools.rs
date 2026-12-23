//! Guesthouse Tools: everything Guesthouse runs in an x64 Windows machine on a Linux or Windows PC,
//! signed: the display driver, Guesthouse's own program as the agent's service and the helper in
//! each session, the window app that starts at sign-in, the Windows host's screen helper and the
//! NVAPI wrapper. It installs where the host's start has always put the guest tools
//! (guest/windows/guest-tools.ps1), under the same Settings > Apps entry, so a guest the host set up
//! is upgraded in place, and the host goes on sending its updates there.

/// Its name, in headings and in Settings > Apps.
pub const NAME: &str = "Guesthouse Tools";
/// The guest tools' folder in Program Files, the one the host's start writes to.
pub const FOLDER: &str = "Guesthouse";
/// The guest tools' entry in Settings > Apps, which guest-tools.ps1 keeps pointing at this
/// setup's uninstaller once it is there.
pub const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\GuesthouseGuestTools";
/// The agent's service is never stopped here: the agent may be what runs this setup. setup.ps1
/// has guest-tools.ps1 hand it over to the new program, as a start does.
pub const SERVICE: Option<&str> = None;
/// The host's guests run Windows 10 too.
pub const NEEDS_WINDOWS_11: bool = false;
/// What the welcome page says it is.
pub const SUMMARY: &str = "What Guesthouse runs in this Windows machine: its display driver, agent and app.";

/// The window app, from the install folder, its shortcut in Start and the button that opens it.
pub const APP_EXE: &str = "guesthouse-guest-app.exe";
pub const APP_NAME: &str = "the Guesthouse window";
pub const APP_TITLE: &str = "Guesthouse window";
pub const SHORTCUT: &str = "Guesthouse.lnk";
pub const SHORTCUT_ABOUT: &str = "Guesthouse: this machine's connection to its PC";
pub const OPEN_APP: &str = "Open Guesthouse";

/// A PC's parts, which this has none of.
pub const VIEWER_EXE: &str = r"viewer\remoteman.exe";
pub const SCREEN_HOST_SETUP: &str = r"screen\remoteman-host-setup.exe";
/// The screen helper, ended before its file is replaced or removed when a task runs it from here;
/// its task starts it again. The agent's program, which runs from here too, is set aside instead
/// (src/archive.rs), as ending it would cut off the host.
pub const ALSO_ENDED: &[(&str, &str)] = &[("guesthouse-screen-helper.exe", "the screen helper")];
/// The install folder's folders that hold only this version's files.
pub const OWN_FOLDERS: &[&str] = &["idd"];

/// What Guesthouse keeps in `C:\ProgramData\Guesthouse` is the host's, and uninstall.ps1's to remove.
pub const KEEPS_MACHINES: bool = false;

pub const STOP_TITLE: &str = "What is running";
pub fn stop_caption(uninstall: bool, _app_installed: bool) -> &'static str {
    if uninstall {
        "The window and the screen helper, closed if they run from here"
    } else {
        "The window and the screen helper, closed first so that their files can be replaced"
    }
}
pub const STOP_WAIT: &str = "";
pub const STOP_REFUSED: &str = "";

pub const SETUP_TITLE: &str = "The agent and the display driver";
pub const SETUP_CAPTION: &str = "setup.ps1 sets up the agent's service and the helpers at sign-in, and gives Windows the display driver, trusting the publisher that signed it";
pub const UNSETUP_TITLE: &str = "The agent and the display driver";
pub fn unsetup_caption(_delete_machines: bool) -> &'static str {
    "uninstall.ps1 takes the agent's service, the helpers, the display driver and what Guesthouse kept here out of Windows"
}
/// What a dry run shows where setup.ps1 would have run.
pub const DRY_INSTALL: &str = "(dry run) the agent's service set up and the display driver given to Windows";
pub const DRY_UNINSTALL: &str = "(dry run) the display driver and the agent's service removed";
/// setup.ps1 ended with 3010.
pub const RESTART_DETAIL: &str = "Windows has to restart before it uses the display driver";
pub const RESTART_NOTICE: &str = "Windows has to restart before it uses the display driver.";
pub const RESTART_LOG: &str = "Windows has to restart before it uses the display driver";

/// The welcome page's list.
pub fn installs(has_app: bool, _has_screen: bool) -> Vec<(&'static str, &'static str)> {
    let mut items = vec![
        (
            "The agent",
            "A service the Guesthouse app on the PC reaches this machine through, and a helper in each session.",
        ),
        (
            "The display driver",
            "The screen Guesthouse shows this machine on, signed by its publisher. Windows is told to trust that publisher; no certificate is made here.",
        ),
        (
            "The screen helper and the NVAPI wrapper",
            "Signed copies, kept in the install folder. Guesthouse on the PC decides when they are used.",
        ),
    ];
    if has_app {
        items.push((
            "The Guesthouse window",
            "It starts at sign-in, beside the clock, with a shortcut in Start.",
        ));
    }
    items
}
/// Under that list.
pub fn welcome_note() -> String {
    "Settings > Apps > Guesthouse Tools removes it again.".to_string()
}
/// An earlier install is there, made by this setup or by the PC's Guesthouse.
pub const REPLACED: &str = "It is replaced.";

/// The page that asks before removing: its list.
pub fn removes(app_installed: bool) -> Vec<(&'static str, &'static str)> {
    let mut items = vec![
        ("The agent", "The PC's Guesthouse can no longer reach this machine: it starts only as a plain one."),
        ("The display driver", "Windows shows its basic display until Guesthouse installs it again."),
        ("The screen helper and the NVAPI wrapper", "The copies in the install folder."),
    ];
    if app_installed {
        items.push(("The Guesthouse window", "With its shortcut in Start."));
    }
    items.push(("Settings > Apps", "Its entry."));
    items
}

pub const PROGRESS: &str = "This takes a minute or so. The screen may go black for a moment while Windows changes drivers. The window can be closed when it is done.";
pub fn installed(_has_app: bool) -> &'static str {
    "Windows has Guesthouse's agent and display driver."
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Its folder and its Settings > Apps entry are the ones the host's start has always made
    /// (guest/windows/guest-tools.ps1 and uninstall.ps1), and neither is another product's: not
    /// the Windows host's entry, not the Mac guest's graphics driver's, which lives inside it.
    #[test]
    fn its_folder_and_entry_are_the_guest_tools() {
        let key = UNINSTALL_KEY.rsplit('\\').next().unwrap();
        let guest_tools = include_str!("../../../../guest/windows/guest-tools.ps1");
        assert!(guest_tools.contains(&format!(r"Uninstall\{key}'")));
        assert!(guest_tools.contains(&format!("Join-Path $env:ProgramFiles '{FOLDER}'")));
        let uninstall = include_str!("../../../../guest/windows/uninstall.ps1");
        assert!(uninstall.contains(&format!(r"Uninstall\{key}'")));
        assert!(uninstall.contains(&format!("Join-Path $env:ProgramFiles '{FOLDER}'")));
        for other in ["Guesthouse", "GuesthouseGraphics"] {
            assert!(!key.eq_ignore_ascii_case(other), "{key}");
        }
        // The Mac guest's setup is in a folder of its own inside this one, which setup.ps1 refuses
        // to install beside.
        let setup = include_str!("../../../../guest/windows-tools/setup.ps1");
        assert!(setup.contains(r"Uninstall\GuesthouseGraphics'"));
    }

    /// What it ends, opens and keeps to itself are files its payload carries (guest/windows-tools),
    /// and the window app is the one guest-tools.ps1 has start at sign-in.
    #[test]
    fn what_it_names_is_in_its_payload() {
        let payload = include_str!("../../../../guest/windows-tools/payload.sh");
        for (exe, _) in ALSO_ENDED {
            assert!(payload.contains(&format!("\"$out/{exe}\"")), "{exe}");
        }
        for folder in OWN_FOLDERS {
            assert!(payload.contains(&format!("$out/{folder}/")), "{folder}");
        }
        assert!(payload.contains(APP_EXE));
        let guest_tools = include_str!("../../../../guest/windows/guest-tools.ps1");
        assert!(guest_tools.contains(&format!("'{APP_EXE}'")));
    }
}
