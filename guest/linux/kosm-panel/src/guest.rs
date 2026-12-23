//! What this guest is, read without changing anything: whether Kosmodrom is up, the graphics device,
//! the driver package, the x86-64 driver, FEX and its rule, graphics.conf, the programs with FEX's
//! Vulkan thunk, and Plasma's Steam switch. One look takes a few files and at most three short
//! programs (`rpm` or `dpkg-query` where install.sh left no version, `guesthouse-steam-quiet status`).

use crate::conf::{Conf, Route};
use crate::fex::{self, Home, Rule, Thunk};
use crate::steam;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const CONF: &str = "/etc/guesthouse/graphics.conf";
/// The pvg driver's folder: a link for each function bound to it, named by its PCI address.
const PVG_DRIVER: &str = "/sys/bus/pci/drivers/pvg";
/// What install.sh leaves when it went well.
const DRIVER_VERSION: &str = "/var/lib/guesthouse/driver-version";
const DRIVER_PACKAGE: &str = "pvg-dkms";

/// Kosmodrom, as the function's sysfs file `kosm` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kosmodrom {
    Up,
    Gone,
    Off,
    /// No function is bound to the pvg driver.
    NoDriver,
}

impl Kosmodrom {
    /// The state in a word, and what it means where that needs saying.
    pub fn words(self) -> (&'static str, Option<&'static str>) {
        match self {
            Kosmodrom::Up => ("up", None),
            Kosmodrom::Gone => {
                ("gone", Some("the Mac's graphics process ended since this boot (until the next one)"))
            }
            Kosmodrom::Off => ("off", Some("the Mac offers no Kosmodrom, or the module has kosm=0")),
            Kosmodrom::NoDriver => ("no pvg driver bound", Some("Kosmodrom is not there")),
        }
    }

    fn of(states: &[String]) -> Kosmodrom {
        if states.is_empty() {
            Kosmodrom::NoDriver
        } else if states.iter().any(|s| s == "up") {
            Kosmodrom::Up
        } else if states.iter().any(|s| s == "gone") {
            Kosmodrom::Gone
        } else {
            Kosmodrom::Off
        }
    }
}

/// One look at the guest.
#[derive(Clone, Debug)]
pub struct Seen {
    pub kosmodrom: Kosmodrom,
    pub device: String,
    /// The driver package's version, when one is installed.
    pub version: Option<String>,
    /// graphics.conf's text; `None` when pvg-mesa is not installed.
    pub conf: Option<String>,
    /// Kosmodrom's driver file for x86-64 programs is there.
    pub x86_driver: bool,
    /// And the one for this machine's own programs, which FEX's thunk takes.
    pub arm_driver: bool,
    /// kosm-mesa's script for FEX's rule is there.
    pub fex_script: bool,
    pub fex: Option<PathBuf>,
    pub rule: Rule,
    /// FEX's thunks are installed: its host library for Vulkan is there.
    pub host_thunks: bool,
    pub thunks: Vec<Thunk>,
    /// Plasma's Steam switch, where there is one: under Plasma, with guesthouse-steam-quiet installed.
    pub steam_quiet: Option<bool>,
}

/// Looks at the guest. It blocks for as long as the programs it asks take, so not on the window's thread.
pub fn look() -> Seen {
    let functions = bound_functions();
    let states: Vec<String> = functions.iter().filter_map(|f| read(&f.join("kosm"))).collect();
    let fex = which("FEX").or_else(|| which("FEXInterpreter"));
    Seen {
        kosmodrom: Kosmodrom::of(&states),
        device: device(functions.first().map(PathBuf::as_path)),
        version: read(Path::new(DRIVER_VERSION))
            .filter(|v| !v.is_empty())
            .or_else(|| package_version(DRIVER_PACKAGE)),
        conf: fs::read(CONF).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
        x86_driver: Path::new(fex::ICD_X86).exists(),
        arm_driver: Path::new(fex::ICD_ARM).exists(),
        fex_script: Path::new(fex::SCRIPT).exists(),
        fex,
        rule: fex::rule_of_path(Path::new(fex::CONFIG)),
        host_thunks: host_thunks(),
        thunks: Home::of_account().thunks(),
        steam_quiet: steam::status(),
    }
}

impl Seen {
    /// The file's rules; with no file, what route.c takes then.
    pub fn conf(&self) -> Conf {
        Conf::parse(self.conf.as_deref().unwrap_or_default())
    }

    /// The status page's rows. `default` is the file's line for every program not named.
    pub fn status(&self, default: Route) -> Vec<Fact> {
        let fact = |name, value: &str, detail: Option<&str>| Fact {
            name,
            value: value.to_owned(),
            detail: detail.map(str::to_owned),
        };
        let (state, meaning) = self.kosmodrom.words();
        let config_stays = format!("{} is left as it is", fex::CONFIG);
        vec![
            fact("Kosmodrom", state, meaning),
            fact("Graphics device", &self.device, None),
            fact("Driver package", self.version.as_deref().unwrap_or("not installed"), None),
            fact("Programs not named in the list", default.label(), None),
            if self.x86_driver {
                fact("Kosmodrom's driver for x86-64 programs", "installed", None)
            } else {
                fact(
                    "Kosmodrom's driver for x86-64 programs",
                    "not installed",
                    Some("x86-64 programs find no GPU"),
                )
            },
            match &self.fex {
                Some(fex) => fact("FEX (runs x86-64 programs)", "installed", Some(&fex.to_string_lossy())),
                None => fact("FEX (runs x86-64 programs)", "not installed", None),
            },
            match self.rule {
                Rule::On => {
                    fact("FEX's rule", "on", Some("every x86-64 program FEX starts draws on Kosmodrom"))
                }
                Rule::Off => fact("FEX's rule", "off", None),
                Rule::Own => fact("FEX's rule", "not kosm-mesa's", Some(&config_stays)),
            },
        ]
    }
}

/// A row of the status page: what is the case in a word or two, and what that means where it
/// needs saying.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fact {
    pub name: &'static str,
    pub value: String,
    pub detail: Option<String>,
}

impl Fact {
    /// The row as a line of text, for where no window opens.
    pub fn line(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{}: {}: {detail}", self.name, self.value),
            None => format!("{}: {}", self.name, self.value),
        }
    }
}

/// A small file's text, trimmed.
fn read(path: &Path) -> Option<String> {
    Some(String::from_utf8_lossy(&fs::read(path).ok()?).trim().to_owned())
}

/// The functions bound to the pvg driver, in the order of their addresses.
fn bound_functions() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(PVG_DRIVER)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.file_name().is_some_and(|name| name.as_encoded_bytes().starts_with(b"0")))
        .collect();
    found.sort();
    found
}

/// The graphics device by its PCI ids: 1af4:10f1 is Kosmodrom's function.
fn device(function: Option<&Path>) -> String {
    let Some(function) = function else { return "none bound to the pvg driver".to_owned() };
    let id = |file: &str| read(&function.join(file)).unwrap_or_default();
    let (vendor, device) = (id("vendor"), id("device"));
    let hex = |id: &str| id.strip_prefix("0x").unwrap_or(id).to_owned();
    match (vendor.as_str(), device.as_str()) {
        ("0x1af4", "0x10f1") => "Kosmodrom (1af4:10f1)".to_owned(),
        _ => format!("{}:{}", hex(&vendor), hex(&device)),
    }
}

/// A program on `PATH`.
pub fn which(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?).map(|folder| folder.join(name)).find(|path| {
        fs::metadata(path).is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
    })
}

/// What a short program prints, when it ends well and prints something.
fn said(program: &str, args: &[&str]) -> Option<String> {
    let out =
        Command::new(which(program)?).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// A package's version, from rpm or dpkg, whichever this system has.
fn package_version(name: &str) -> Option<String> {
    said("rpm", &["-q", "--qf", "%{VERSION}", name])
        .or_else(|| said("dpkg-query", &["-W", "-f", "${Version}", name]))
}

/// FEX's host library for Vulkan, in `/usr/lib*/fex-emu` or `/usr/lib/*/fex-emu` (Debian's).
fn host_thunks() -> bool {
    const LIBRARY: &str = "fex-emu/HostThunks/libvulkan-host.so";
    let folders = |of: &str| -> Vec<PathBuf> {
        fs::read_dir(of).into_iter().flatten().filter_map(|entry| Some(entry.ok()?.path())).collect()
    };
    let lib =
        |path: &PathBuf| path.file_name().is_some_and(|name| name.as_encoded_bytes().starts_with(b"lib"));
    folders("/usr")
        .iter()
        .filter(|path| lib(path))
        .chain(&folders("/usr/lib"))
        .any(|f| f.join(LIBRARY).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kosmodrom_is_up_when_one_function_says_so() {
        let states = |words: &[&str]| words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        assert_eq!(Kosmodrom::of(&states(&[])), Kosmodrom::NoDriver);
        assert_eq!(Kosmodrom::of(&states(&["off", "up"])), Kosmodrom::Up);
        assert_eq!(Kosmodrom::of(&states(&["gone", "off"])), Kosmodrom::Gone);
        assert_eq!(Kosmodrom::of(&states(&["off"])), Kosmodrom::Off);
        assert_eq!(Kosmodrom::of(&states(&[""])), Kosmodrom::Off);
    }
}
