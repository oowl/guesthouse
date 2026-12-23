//! What Windows answers, read into facts: names, IDs, command lines and status numbers. Plain text and
//! numbers in, so it is tested on any system; the calls that get them are in src/windows/gather.rs.

use crate::facts::{DeviceState, ServiceState};

/// The address the host serves the shared folder at, inside the VM.
pub const SHARE_HOST: &str = "10.0.2.4";

/// A device node that started (cfgmgr32's DN_STARTED).
pub const DN_STARTED: u32 = 0x0000_0008;
/// A device node with a problem code (DN_HAS_PROBLEM).
pub const DN_HAS_PROBLEM: u32 = 0x0000_0400;
/// The problem code of a device someone disabled (CM_PROB_DISABLED).
pub const CM_PROB_DISABLED: u32 = 22;
/// The problem code of a device whose driver waits for Windows to restart (CM_PROB_NEED_RESTART).
pub const CM_PROB_NEED_RESTART: u32 = 14;

/// The scripts of the viewer's helpers, as the session's helper starts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperScript {
    Clipboard,
    Files,
    WindowSize,
    AppWindows,
    IdleInput,
}

impl HelperScript {
    pub const ALL: [HelperScript; 5] = [
        HelperScript::Clipboard,
        HelperScript::Files,
        HelperScript::WindowSize,
        HelperScript::AppWindows,
        HelperScript::IdleInput,
    ];

    /// Its name, as the host asks for it: the script's without `.ps1`.
    pub fn name(self) -> &'static str {
        match self {
            HelperScript::Clipboard => "clipboard",
            HelperScript::Files => "files",
            HelperScript::WindowSize => "window-size",
            HelperScript::AppWindows => "app-windows",
            HelperScript::IdleInput => "idle-input",
        }
    }

    pub fn file(self) -> String {
        format!("{}.ps1", self.name())
    }
}

/// The helper a Guesthouse program runs in place of its script, as `guesthouse-guest.exe viewer
/// clipboard` (guest/windows/app's viewer.rs), by its command line.
pub fn viewer_helper(command_line: &str) -> Option<HelperScript> {
    let line = command_line.to_ascii_lowercase();
    let mut words = line.split_whitespace().map(|w| w.trim_matches('"'));
    words.find(|word| *word == "viewer")?;
    let name = words.next()?;
    HelperScript::ALL.into_iter().find(|script| script.name() == name)
}

/// The loopback port each of the viewer's helpers listens on; the idle-input helper has none.
pub fn helper_port(port: u16) -> Option<HelperScript> {
    match port {
        8766 => Some(HelperScript::Clipboard),
        8767 => Some(HelperScript::Files),
        8768 => Some(HelperScript::WindowSize),
        8769 => Some(HelperScript::AppWindows),
        _ => None,
    }
}

/// Whether a helper's port is held by a helper: a Guesthouse program (`guesthouse-*.exe`, in
/// Guesthouse's folder when its path is known), or, for older tools, PowerShell running that helper's
/// script (taken on trust when its command line can't be read).
pub fn owns_helper(exe: &str, path: Option<&str>, command_line: Option<&str>, helper: HelperScript) -> bool {
    if is_guesthouse_program(exe) {
        return path.is_none_or(|path| {
            let path = path.to_ascii_lowercase();
            path.rsplit_once('\\').is_some_and(|(folder, _)| folder.ends_with(r"\guesthouse"))
        });
    }
    is_powershell(exe) && command_line.is_none_or(|line| helper_script(line) == Some(helper))
}

/// Whether a process's file name is one of Guesthouse's programs that may run a helper.
pub fn is_guesthouse_program(exe: &str) -> bool {
    let exe = exe.to_ascii_lowercase();
    exe.starts_with("guesthouse-") && exe.ends_with(".exe")
}

/// Whether an ID of a PCI device is the VM's virtio-serial controller, in its transitional or its
/// modern form, as `serial-controller.cs` and the agent have it.
pub fn is_serial_controller(id: &str) -> bool {
    let id = id.to_ascii_uppercase();
    id.starts_with(r"PCI\VEN_1AF4&DEV_1003&") || id.starts_with(r"PCI\VEN_1AF4&DEV_1043&")
}

/// Whether a process's file name is the session's helper, which runs as a copy named
/// `guesthouse-session-<hash>.exe`.
pub fn is_session_helper(exe: &str) -> bool {
    let exe = exe.to_ascii_lowercase();
    exe.starts_with("guesthouse-session-") && exe.ends_with(".exe")
}

/// Whether a process's file name is Windows PowerShell's, which runs the viewer's helpers.
pub fn is_powershell(exe: &str) -> bool {
    exe.eq_ignore_ascii_case("powershell.exe")
}

/// Which helper a PowerShell command line runs: a script in Guesthouse's folder (or the older
/// gpupv's), named last in its path and followed by a space, a quote or the end. The same test as
/// `Get-ScriptHelpers` in guest-tools.ps1.
pub fn helper_script(command_line: &str) -> Option<HelperScript> {
    let line = command_line.to_ascii_lowercase();
    HelperScript::ALL.into_iter().find(|script| {
        [r"\guesthouse\", r"\gpupv\"].iter().any(|folder| {
            let wanted = format!("{folder}{}", script.file());
            line.match_indices(&wanted).any(|(at, _)| {
                let rest = &line[at + wanted.len()..];
                let rest = rest.strip_prefix('"').unwrap_or(rest);
                rest.is_empty() || rest.starts_with(char::is_whitespace)
            })
        })
    })
}

/// Whether a mapped drive's remote name is the host's shared folder: Windows' WebDAV client names it
/// `\\10.0.2.4\DavWWWRoot\KEY`, or with `@PORT` after the address.
pub fn is_shared_folder(remote: &str) -> bool {
    let remote = remote.to_ascii_lowercase();
    let host = format!(r"\\{SHARE_HOST}");
    remote.strip_prefix(&host).is_some_and(|rest| rest.starts_with('\\') || rest.starts_with('@'))
}

/// Whether a device's hardware IDs are Guesthouse's display driver's, as its INF lists them.
pub fn is_guesthouse_display(hardware_ids: &[String]) -> bool {
    hardware_ids.iter().any(|id| {
        id.eq_ignore_ascii_case(r"Root\GuesthouseDisplay") || id.eq_ignore_ascii_case("GuesthouseDisplay")
    })
}

/// UTF-16 up to its first nul, as text.
pub fn wide_text(wide: &[u16]) -> String {
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end])
}

/// A list of strings each ended by a nul, the list by another (REG_MULTI_SZ), as text.
pub fn multi_text(wide: &[u16]) -> Vec<String> {
    let text = String::from_utf16_lossy(wide);
    let mut out = Vec::new();
    for part in text.split('\0') {
        if part.is_empty() {
            break;
        }
        out.push(part.to_owned());
    }
    out
}

/// A device node's status and problem code, as a state.
pub fn device_state(status: u32, problem: u32) -> DeviceState {
    if status & DN_HAS_PROBLEM != 0 {
        match problem {
            CM_PROB_DISABLED => DeviceState::Disabled,
            CM_PROB_NEED_RESTART => DeviceState::NeedsRestart,
            other => DeviceState::Problem(other),
        }
    } else if status & DN_STARTED != 0 {
        DeviceState::Working
    } else {
        DeviceState::NotStarted
    }
}

/// A service's current state, as SERVICE_STATUS has it.
pub fn service_state(current: u32) -> Option<ServiceState> {
    match current {
        1 => Some(ServiceState::Stopped),
        2 => Some(ServiceState::Starting),
        3 => Some(ServiceState::Stopping),
        4 => Some(ServiceState::Running),
        // Continuing and pausing both end paused or running; neither is ready.
        5 | 6 => Some(ServiceState::Starting),
        7 => Some(ServiceState::Paused),
        _ => None,
    }
}

/// Windows' name, as `Windows 11 Pro 24H2 (build 26100)`. Windows 11 still calls itself Windows 10 in
/// the registry's ProductName; its build tells them apart.
pub fn system_name(
    product: Option<&str>,
    display_version: Option<&str>,
    build: Option<&str>,
) -> Option<String> {
    let product = product?.trim();
    let number = build.and_then(|build| build.trim().parse::<u32>().ok());
    let mut name = match number {
        Some(number) if number >= 22000 && product.starts_with("Windows 10") => {
            format!("Windows 11{}", &product["Windows 10".len()..])
        }
        _ => product.to_owned(),
    };
    if let Some(version) = display_version.map(str::trim).filter(|v| !v.is_empty()) {
        name.push(' ');
        name.push_str(version);
    }
    if let Some(build) = build.map(str::trim).filter(|b| !b.is_empty()) {
        name.push_str(&format!(" (build {build})"));
    }
    Some(name)
}

/// NVIDIA's own driver version from Windows' four-part one: the last five digits of its last two
/// parts, as `32.0.15.6094` is 560.94.
pub fn nvidia_version(windows_version: &str) -> Option<String> {
    let parts: Vec<&str> = windows_version.trim().split('.').collect();
    let [first, _, third, fourth] = parts[..] else { return None };
    if ![third, fourth].iter().all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    // NVIDIA's own numbering, as 32.0.15.6094 or 27.21.14.5671: a first part past 20 and a third
    // of two digits. Under GPU-PV Windows shows Microsoft's, as 10.0.26100.1150, which isn't it.
    let first: u32 = first.parse().ok()?;
    if !(21..=99).contains(&first) || third.len() != 2 {
        return None;
    }
    let digits = format!("{third}{fourth:0>4}");
    let last = &digits[digits.len().checked_sub(5)?..];
    Some(format!("{}.{}", last[..3].trim_start_matches('0'), &last[3..]))
}

/// Whether an adapter's maker or name is NVIDIA's.
pub fn is_nvidia(name: &str, manufacturer: Option<&str>) -> bool {
    let nvidia = |text: &str| text.to_ascii_lowercase().contains("nvidia");
    nvidia(name) || manufacturer.is_some_and(nvidia)
}

/// The known folders Windows 11 writes at the start of a tray icon's ExecutablePath in place of
/// their paths: Program Files and Program Files (x86).
const PROGRAM_FILES_ID: &str = "{6D809377-6AF0-444B-8957-A3773F02200E}";
const PROGRAM_FILES_X86_ID: &str = "{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}";

/// Whether a tray icon's ExecutablePath, as Windows 11 keeps it under NotifyIconSettings, is this
/// exe's path.
pub fn same_exe(registered: &str, exe: &str, program_files: &str, program_files_x86: &str) -> bool {
    let registered = registered.trim();
    let expanded = [(PROGRAM_FILES_ID, program_files), (PROGRAM_FILES_X86_ID, program_files_x86)]
        .iter()
        .find_map(|(id, folder)| {
            let rest = registered.get(..id.len()).filter(|head| head.eq_ignore_ascii_case(id))?;
            Some(format!("{}{}", folder.trim_end_matches('\\'), &registered[rest.len()..]))
        })
        .unwrap_or_else(|| registered.to_owned());
    expanded.eq_ignore_ascii_case(exe.trim())
}

/// The tray icon's dot for a state, painted into a square icon's pixels (0xAARRGGBB, top row
/// first): a filled circle in the bottom right corner, a third of the icon across, ringed in
/// white so it shows on any taskbar.
pub fn paint_dot(pixels: &mut [u32], size: usize, colour: u32) {
    if size == 0 || pixels.len() < size * size {
        return;
    }
    let radius = size as f32 * 0.22;
    let ring = (size as f32 / 16.0).max(1.0);
    let centre = size as f32 - radius - ring;
    for y in 0..size {
        for x in 0..size {
            let (dx, dy) = (x as f32 + 0.5 - centre, y as f32 + 0.5 - centre);
            let distance = (dx * dx + dy * dy).sqrt();
            if distance <= radius {
                pixels[y * size + x] = 0xff00_0000 | (colour & 0x00ff_ffff);
            } else if distance <= radius + ring {
                pixels[y * size + x] = 0xffff_ffff;
            }
        }
    }
}

/// Whether Windows' list of files to replace at the next restart (PendingFileRenameOperations) holds
/// one in `folder`, as an update of Guesthouse Tools leaves when a file was in use.
pub fn renames_touch(entries: &[String], folder: &str) -> bool {
    let folder = folder.trim_end_matches('\\').to_ascii_lowercase();
    if folder.is_empty() {
        return false;
    }
    entries.iter().any(|entry| {
        // As `\??\C:\Program Files\Guesthouse\x.dll`.
        let entry = entry.to_ascii_lowercase();
        let entry = entry.trim_start_matches(r"\??\");
        entry.starts_with(&format!("{folder}\\"))
    })
}

#[cfg(test)]
mod tests;
