// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The environment of processes started by the Mac app, agent and helpers.
//! Start from empty every time, including on helper replacement. Never forward a prefix.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

const BASE: &[&str] = &["HOME", "USER", "LOGNAME", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ"];
const AGENT: &[&str] = &[
    "GUESTHOUSE_PVG_HOST",
    "GUESTHOUSE_RMHOST",
    "GUESTHOUSE_SHARE",
    "GUESTHOUSE_VDEC",
    "GUESTHOUSE_SWTPM",
    "GUESTHOUSE_SECURE_BOOT_CODE",
    "GUESTHOUSE_DRIVER_DIR",
    "GUESTHOUSE_FIRMWARE_DIR",
    "GUESTHOUSE_INSTALL_FAKE",
    "GUESTHOUSE_INSTALL_FAKE_PAUSE_MS",
    "GUESTHOUSE_SHUTDOWN_TIMEOUT_MS",
    "GUESTHOUSE_START_TIMEOUT_MS",
    "GUESTHOUSE_DEBUG_POWER",
    "GUESTHOUSE_DEBUG_PRESSURE",
    "GUESTHOUSE_REPLACE_WINDOWS_HELPER",
    "GUESTHOUSE_HOSTMEM_MB",
    "GUESTHOUSE_HOST_SWAP_MB",
];
const GRAPHICS: &[&str] = &[
    "GUESTHOUSE_KOSM_HOST",
    "GUESTHOUSE_KOSM_ARCHIVE",
    "GUESTHOUSE_KOSM_STATS_MS",
    "GUESTHOUSE_KOSM_SPIN_US",
    "GUESTHOUSE_KOSM_NAP_US",
    "GUESTHOUSE_KOSM_NAPS",
    "GUESTHOUSE_KOSM_HDR10",
    "GUESTHOUSE_KOSM_ZERO_COPY_SCANOUT",
    "GUESTHOUSE_KOSM",
    "GUESTHOUSE_PVG_FRAME_DIR",
];
const JAIL: &[&str] = &["GUESTHOUSE_JAIL"];
const BROKER: &[&str] = &["GUESTHOUSE_NO_FRAME_SYNC_BROKER"];
pub const SUPPORT: &str = "GUESTHOUSE_SUPPORT_DIR";
/// A launcher can require a particular development store. This is only a veto:
/// even a matching value can never enable a release override.
pub const REQUIRE_SUPPORT: &str = "GUESTHOUSE_REQUIRE_SUPPORT_DIR";

pub fn isolated() -> bool {
    std::env::var_os(REQUIRE_SUPPORT).is_some()
}

pub fn support_allowed() -> bool {
    matches_requirement(std::env::var_os(REQUIRE_SUPPORT).as_deref(), development(SUPPORT).as_deref())
}

fn matches_requirement(required: Option<&OsStr>, selected: Option<&OsStr>) -> bool {
    required.is_none_or(|path| Path::new(path).is_absolute() && Some(path) == selected)
}

pub const OPEN_APP: &str = "GUESTHOUSE_OPEN_APP";

/// Runtime switches for development builds only. Do not even look up a release override.
pub fn development(name: &str) -> Option<OsString> {
    cfg!(debug_assertions).then(|| std::env::var_os(name)).flatten()
}

pub fn text(name: &str) -> Option<String> {
    development(name)?.into_string().ok()
}

#[derive(Clone, Copy)]
pub enum Child<'a> {
    /// System tools, rmhost, frame capture and WebDAV. A share is added
    /// explicitly from the machine settings, never from the parent's environment.
    Tool,
    Archive,
    Agent(&'a Path),
    Viewer {
        support: &'a Path,
        socket: bool,
        program: Option<&'a str>,
    },
    Graphics,
    /// TPM, video decoder or a graphics keeper.
    Helper,
}

impl Child<'_> {
    pub fn command(self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        self.configure(&mut command, cfg!(debug_assertions), |name| std::env::var_os(name));
        command
    }

    fn configure(self, cmd: &mut Command, debug: bool, read: impl Fn(&str) -> Option<OsString>) {
        cmd.env_clear().env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        let copy = |cmd: &mut Command, names: &[&str]| {
            for name in names {
                if let Some(value) = read(name) {
                    cmd.env(name, value);
                }
            }
        };
        copy(cmd, BASE);
        if matches!(self, Self::Archive) {
            cmd.env("COPYFILE_DISABLE", "1");
        }
        // A selected Windows program is a request from the app. It is never inherited.
        if let Self::Viewer { program: Some(key), .. } = self {
            cmd.env(OPEN_APP, key);
        }
        if !debug {
            return;
        }
        if matches!(self, Self::Agent(_) | Self::Viewer { .. } | Self::Graphics) {
            copy(cmd, &[REQUIRE_SUPPORT]);
        }
        match self {
            Self::Tool | Self::Archive => {}
            Self::Agent(support) => {
                cmd.env(SUPPORT, support);
                for names in [AGENT, GRAPHICS, JAIL, BROKER] {
                    copy(cmd, names);
                }
            }
            Self::Viewer { support, socket, .. } => {
                cmd.env(SUPPORT, support);
                if socket {
                    cmd.env("GUESTHOUSE_AGENT", "socket");
                }
                copy(cmd, BROKER);
            }
            Self::Graphics => {
                copy(cmd, &[SUPPORT]);
                for names in [GRAPHICS, JAIL, BROKER] {
                    copy(cmd, names);
                }
            }
            Self::Helper => copy(cmd, JAIL),
        }
    }
}

/// A share belongs only to its WebDAV server.
pub fn share(path: &Path, key: &str, access: &str) -> Vec<(&'static str, String)> {
    vec![
        ("SHARE", path.display().to_string()),
        ("SHARE_KEY", key.to_owned()),
        ("SHARE_ACCESS", access.to_owned()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn a_required_store_must_be_selected_even_when_a_release_ignores_overrides() {
        let own = OsStr::new("/tmp/gw1");
        assert!(matches_requirement(None, None));
        assert!(matches_requirement(Some(own), Some(own)));
        assert!(!matches_requirement(Some(own), None));
        assert!(!matches_requirement(Some(own), Some(OsStr::new("/tmp/gw2"))));
        for path in ["", "relative"] {
            assert!(!matches_requirement(Some(OsStr::new(path)), Some(OsStr::new(path))));
        }
    }

    #[test]
    fn release_children_start_empty_and_get_only_the_base_and_explicit_requests() {
        let dir = Path::new("/test");
        for role in [
            Child::Tool,
            Child::Agent(dir),
            Child::Graphics,
            Child::Helper,
            Child::Viewer { support: dir, socket: true, program: None },
        ] {
            let mut cmd = Command::new("/usr/bin/env");
            cmd.env("UNLISTED", "private").env("SHARE_KEY", "stale");
            role.configure(&mut cmd, false, |name| {
                assert!(BASE.contains(&name));
                (name == "LANG").then(|| "C".into())
            });
            let output = cmd.output().unwrap();
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            let vars: BTreeMap<_, _> = text.lines().filter_map(|line| line.split_once('=')).collect();
            assert_eq!(vars, BTreeMap::from([("LANG", "C"), ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")]));
        }
        let mut viewer = Command::new("/usr/bin/env");
        Child::Viewer { support: dir, socket: true, program: Some("selected") }.configure(
            &mut viewer,
            false,
            |_| Some("inherited".into()),
        );
        assert!(
            viewer.get_envs().any(|(key, value)| key == OPEN_APP && value == Some(OsStr::new("selected")))
        );
    }

    #[test]
    fn development_switches_follow_only_their_own_helpers() {
        let dir = Path::new("/test");
        let has = |role: Child<'_>, name: &str| {
            let mut cmd = Command::new("/usr/bin/env");
            role.configure(&mut cmd, true, |_| Some("test".into()));
            cmd.get_envs().any(|(key, _)| key == name)
        };
        assert!(has(Child::Agent(dir), REQUIRE_SUPPORT));
        assert!(has(Child::Viewer { support: dir, socket: true, program: None }, REQUIRE_SUPPORT));
        assert!(has(Child::Graphics, REQUIRE_SUPPORT));
        assert!(!has(Child::Tool, REQUIRE_SUPPORT));
        assert!(has(Child::Agent(dir), "GUESTHOUSE_DEBUG_POWER"));
        assert!(!has(Child::Graphics, "GUESTHOUSE_DEBUG_POWER"));
        assert!(has(Child::Agent(dir), "GUESTHOUSE_DEBUG_PRESSURE"));
        assert!(!has(Child::Graphics, "GUESTHOUSE_DEBUG_PRESSURE"));
        assert!(has(Child::Graphics, "GUESTHOUSE_KOSM_HOST"));
        assert!(has(Child::Helper, "GUESTHOUSE_JAIL"));
        assert!(!has(Child::Tool, "GUESTHOUSE_JAIL"));
        assert!(!has(Child::Agent(dir), "GUESTHOUSE_UNLISTED"));
        assert!(!has(Child::Helper, "SHARE_KEY"));
        assert!(!has(Child::Viewer { support: dir, socket: false, program: None }, OPEN_APP));
        assert_eq!(development("PATH").is_some(), cfg!(debug_assertions));
    }
}
