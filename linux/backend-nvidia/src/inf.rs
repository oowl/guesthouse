//! Reading the guest driver's INF files, which setup unpacked from the user's own installer.
//!
//! Desktop cards are in `nv_dispi.inf`. A laptop's card is only in the INF of the laptop's maker,
//! once for each laptop, with the subsystem that laptop gives it.

use crate::profile::GuestArch;
use std::collections::HashMap;
use std::path::Path;
use std::{fs, io};

/// The file's name in the driver's folder.
pub const INF_NAME: &str = "nv_dispi.inf";
const INF_ENDING: &str = ".inf";
const SUBSYSTEM_PREFIX: &str = "&subsys_";

/// Package discovery can also inspect a driver for another architecture.
const ARCHITECTURES: [GuestArch; 2] = match GuestArch::for_host() {
    GuestArch::X86_64 => [GuestArch::X86_64, GuestArch::Aarch64],
    GuestArch::Aarch64 => [GuestArch::Aarch64, GuestArch::X86_64],
};

/// How well a device list's line fits the card. Better is greater.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fit {
    /// The device, for another laptop.
    OtherSubsystem,
    /// The device, whatever its subsystem.
    Device,
    /// The device and the card's own subsystem.
    Subsystem,
}

/// The INFs in a driver's folder: `nv_dispi.inf`, then the others by name.
pub fn read_infs(folder: &Path) -> io::Result<Vec<Vec<u8>>> {
    let mut names: Vec<_> = fs::read_dir(folder)?
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .filter_map(|name| name.into_string().ok())
        .filter(|name| name.to_ascii_lowercase().ends_with(INF_ENDING))
        .collect();
    if names.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no NVIDIA driver INF"));
    }
    // Some ARM64 packages only have a model-specific display INF.
    names.sort_by(|a, b| {
        let rank = |name: &str| !name.eq_ignore_ascii_case(INF_NAME);
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });
    names.into_iter().map(|name| fs::read(folder.join(name))).collect()
}

/// The INF that lists the card best, and its section there. The first INF wins a tie.
pub fn card_section(infs: &[Inf], vendor: u16, device: u16, subsystem: u32) -> Option<(&Inf, String)> {
    card_section_for(infs, vendor, device, subsystem, None).map(|(inf, section, _)| (inf, section))
}

pub(crate) fn card_section_for(
    infs: &[Inf],
    vendor: u16,
    device: u16,
    subsystem: u32,
    arch: Option<GuestArch>,
) -> Option<(&Inf, String, GuestArch)> {
    let pick = |arch| {
        let mut best: Option<(Fit, &Inf, String)> = None;
        for inf in infs {
            if let Some((fit, section)) = inf.card_fit_for(vendor, device, subsystem, arch)
                && best.as_ref().is_none_or(|(known, _, _)| fit > *known)
            {
                best = Some((fit, inf, section));
            }
        }
        best.map(|(_, inf, section)| (inf, section, arch))
    };
    match arch {
        Some(arch) => pick(arch),
        None => ARCHITECTURES.into_iter().find_map(pick),
    }
}
const SERVICE_BINARY: &str = "ServiceBinary";
const KERNEL_DRIVER_ENDING: &str = ".sys";

/// An INF's sections in file order. Names are lower case, as INF names ignore case.
#[derive(Debug, Default)]
pub struct Inf {
    sections: Vec<(String, Vec<String>)>,
    by_name: HashMap<String, usize>,
}

/// A value for the adapter's registry key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InfValue {
    Number(u32),
    Text(String),
    TextList(Vec<String>),
}

fn section_header(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('[')?;
    let (name, after) = rest.split_once(']')?;
    let after = after.trim_start();
    (!name.is_empty() && (after.is_empty() || after.starts_with(';'))).then_some(name)
}

/// The text of a quoted string list.
fn quoted(text: &str) -> Vec<String> {
    text.split('"').skip(1).step_by(2).map(str::to_owned).collect()
}

fn parse_number(text: &str) -> Option<u32> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

impl Inf {
    /// Reads a Latin-1 INF or a Windows Unicode INF with a UTF-16LE BOM.
    pub fn parse(bytes: &[u8]) -> Self {
        let text = if let Some(bytes) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            let units: Vec<_> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
            String::from_utf16_lossy(&units)
        } else {
            bytes.iter().map(|&byte| char::from(byte)).collect()
        };
        let mut inf = Self::default();
        let mut current = None;
        for line in text.lines().map(str::trim) {
            if let Some(name) = section_header(line) {
                current = Some(inf.section_index(name.to_lowercase()));
            } else if let Some(index) = current.filter(|_| !line.is_empty() && !line.starts_with(';')) {
                inf.sections[index].1.push(line.to_owned());
            }
        }
        inf
    }

    /// The file name of the kernel driver, from the service the INF installs for it.
    pub fn kernel_driver(&self) -> Option<&str> {
        self.sections.iter().flat_map(|(_, lines)| lines).find_map(|line| service_binary(line))
    }

    /// A mixed package can name more than one kernel driver. Follow the
    /// selected model's AddService directive before using the package default.
    pub(crate) fn kernel_driver_for(&self, section: &str) -> Option<&str> {
        self.section(&format!("{section}.services"))
            .iter()
            .find_map(|line| {
                let (key, value) = line.split_once('=')?;
                if !key.trim().eq_ignore_ascii_case("AddService") {
                    return None;
                }
                let name = value.split(',').nth(2)?.trim().to_lowercase();
                self.section(&name).iter().find_map(|line| service_binary(line))
            })
            .or_else(|| self.kernel_driver())
    }

    fn section_index(&mut self, name: String) -> usize {
        if let Some(&index) = self.by_name.get(&name) {
            return index;
        }
        self.sections.push((name.clone(), Vec::new()));
        self.by_name.insert(name, self.sections.len() - 1);
        self.sections.len() - 1
    }

    fn section(&self, name: &str) -> &[String] {
        self.by_name.get(name).map_or(&[], |&index| &self.sections[index].1)
    }

    /// The card's install section, from the device lists, and how well its line fits. The subsystem
    /// is as the INF writes it, the subsystem's device in the high half. Of lines that fit as well,
    /// the last wins, as the last list is for the newest Windows.
    pub fn card_fit(&self, vendor: u16, device: u16, subsystem: u32) -> Option<(Fit, String)> {
        ARCHITECTURES.into_iter().find_map(|arch| self.card_fit_for(vendor, device, subsystem, arch))
    }

    fn card_fit_for(
        &self,
        vendor: u16,
        device: u16,
        subsystem: u32,
        arch: GuestArch,
    ) -> Option<(Fit, String)> {
        let wanted = format!("pci\\ven_{vendor:04x}&dev_{device:04x}");
        let mut found: Option<(Fit, String)> = None;
        for (name, lines) in &self.sections {
            let Some(target) = name.strip_prefix("nvidia_devices.") else { continue };
            if !arch.matches_inf(target.split('.').next().unwrap_or_default()) {
                continue;
            }
            for line in lines {
                let value = line.split_once('=').map_or("", |(_, value)| value);
                let mut parts = value.split(',').map(str::trim);
                let (Some(section), Some(id)) = (parts.next(), parts.next()) else { continue };
                let id = id.to_lowercase();
                let Some(rest) = id.strip_prefix(&wanted) else { continue };
                let fit = match rest.strip_prefix(SUBSYSTEM_PREFIX) {
                    None if rest.is_empty() || rest.starts_with('&') => Fit::Device,
                    None => continue,
                    Some(given) => match given.get(..8).map(|digits| u32::from_str_radix(digits, 16)) {
                        Some(Ok(given)) if given == subsystem => Fit::Subsystem,
                        _ => Fit::OtherSubsystem,
                    },
                };
                if found.as_ref().is_none_or(|(known, _)| fit >= *known) {
                    found = Some((fit, section.to_lowercase()));
                }
            }
        }
        found
    }

    /// The values under the adapter's key that a card's section adds, by name. `%13%` stands for
    /// the driver's folder.
    pub fn adapter_values(&self, section: &str, driver_folder: &str) -> HashMap<String, InfValue> {
        let mut found = HashMap::new();
        for line in self.section(section) {
            let Some((key, lists)) = line.split_once('=') else { continue };
            if !key.trim().eq_ignore_ascii_case("addreg") {
                continue;
            }
            for name in lists.split(',') {
                for entry in self.section(&name.trim().to_lowercase()) {
                    if let Some((name, value)) = parse_value(entry, driver_folder) {
                        found.insert(name, value);
                    }
                }
            }
        }
        found
    }
}

fn service_binary(line: &str) -> Option<&str> {
    let (key, path) = line.split_once('=')?;
    if !key.trim().eq_ignore_ascii_case(SERVICE_BINARY) {
        return None;
    }
    let file = path.trim().trim_matches('"').rsplit('\\').next()?;
    file.to_ascii_lowercase().ends_with(KERNEL_DRIVER_ENDING).then_some(file)
}

fn parse_value(entry: &str, driver_folder: &str) -> Option<(String, InfValue)> {
    let (root, rest) = entry.split_once(',')?;
    if !root.trim().eq_ignore_ascii_case("HKR") {
        return None;
    }
    let rest = rest.trim_start().strip_prefix(',')?;
    let (name, rest) = rest.split_once(',')?;
    let name = name.trim().trim_matches('"');
    let (kind, value) = rest.split_once(',')?;
    let kind = kind.trim().to_ascii_uppercase();
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let expand = |text: String| text.replace("%13%", driver_folder);
    let value = match kind.as_str() {
        "%REG_DWORD%" | "0X00010001" => InfValue::Number(parse_number(value.trim())?),
        "%REG_SZ%" | "0X00000000" | "" => {
            let text = quoted(value).into_iter().next().unwrap_or_else(|| value.trim().to_owned());
            InfValue::Text(expand(text))
        }
        "%REG_MULTI_SZ%" | "0X00010000" => {
            InfValue::TextList(quoted(value).into_iter().map(expand).collect())
        }
        _ => return None,
    };
    Some((name.to_owned(), value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VENDOR: u16 = 0x10DE;
    const TEXT: &str = "[Version]\n\
        DriverVer = 01/02/2026,1.2.3.4\n\
        ; a comment\n\
        [Nvidia_Devices.NTamd64.10.0]\n\
        %A% = Section_A, PCI\\VEN_10DE&DEV_1234&SUBSYS_0\n\
        [NVIDIA_Devices.NTamd64.10.0...1]\n\
        %A% = Section_B, PCI\\VEN_10DE&DEV_1234\n\
        [section_b]\n\
        AddReg = list_one, List_Two\n\
        [list_one]\n\
        HKR,,Number,%REG_DWORD%,0x10\n\
        HKR,,Plain,%REG_DWORD%,10\n\
        HKR,,Text,%REG_SZ%,\"%13%\\file.dll\"\n\
        HKR,,Other,%REG_NONE%,\"x\"\n\
        [list_two]\n\
        HKR,,Many,%REG_MULTI_SZ%,\"a\",\"%13%\\b\"\n\
        [services]\n\
        ServiceBinary = %13%\\Helper\\helper.exe\n\
        ServiceBinary = %13%\\kernel.sys\n";

    fn inf() -> Inf {
        Inf::parse(TEXT.as_bytes())
    }

    #[test]
    fn the_last_device_list_wins() {
        assert_eq!(inf().card_fit(VENDOR, 0x1234, 0), Some((Fit::Device, "section_b".into())));
    }

    const LAPTOP_TEXT: &str = "[NVIDIA_Devices.NTamd64.10.0...1]\n\
        %A% = Section_C, PCI\\VEN_10DE&DEV_25A2&SUBSYS_01561558\n\
        %B% = Section_D, PCI\\VEN_10DE&DEV_25A2&SUBSYS_3A5817AA\n\
        %C% = Section_E, PCI\\VEN_10DE&DEV_25A20\n";

    #[test]
    fn a_laptops_card_takes_the_line_for_its_own_subsystem() {
        let laptop = Inf::parse(LAPTOP_TEXT.as_bytes());
        assert_eq!(laptop.card_fit(VENDOR, 0x25A2, 0x0156_1558), Some((Fit::Subsystem, "section_c".into())));
        assert_eq!(laptop.card_fit(VENDOR, 0x25A2, 0x3A58_17AA), Some((Fit::Subsystem, "section_d".into())));
        let other = laptop.card_fit(VENDOR, 0x25A2, 0x1234_5678);
        assert_eq!(other, Some((Fit::OtherSubsystem, "section_d".into())));
        assert_eq!(laptop.card_fit(VENDOR, 0x25A, 0), None, "a longer device number is another card");
    }

    #[test]
    fn the_inf_that_fits_best_wins_and_the_first_wins_a_tie() {
        let infs = [inf(), Inf::parse(LAPTOP_TEXT.as_bytes()), Inf::parse(LAPTOP_TEXT.as_bytes())];
        let (found, section) = card_section(&infs, VENDOR, 0x25A2, 0x3A58_17AA).unwrap();
        assert!(std::ptr::eq(found, &infs[1]));
        assert_eq!(section, "section_d");
        let (found, section) = card_section(&infs, VENDOR, 0x1234, 0x3A58_17AA).unwrap();
        assert!(std::ptr::eq(found, &infs[0]));
        assert_eq!(section, "section_b");
        assert!(card_section(&infs, VENDOR, 0x9999, 0).is_none());
    }

    #[test]
    fn arm64ec_model_selects_its_own_service_from_a_mixed_package() {
        let mixed = format!(
            "{TEXT}\n[NVIDIA_Devices.NTarm64ec.10.0]\n\
            %A% = Arm, PCI\\VEN_10DE&DEV_1234\n[Arm.Services]\n\
            AddService = nvlddmkm, 0x00000002, ArmKernel\n[ArmKernel]\n\
            ServiceBinary = \"%13%\\arm.sys\"\n"
        );
        let infs = [Inf::parse(mixed.as_bytes())];
        let (inf, section, _) = card_section_for(&infs, VENDOR, 0x1234, 0, Some(GuestArch::Aarch64)).unwrap();
        assert_eq!(inf.kernel_driver_for(&section), Some("arm.sys"));
        let (inf, section) = card_section(&infs, VENDOR, 0x1234, 0).unwrap();
        let native = if cfg!(target_arch = "aarch64") { "arm.sys" } else { "kernel.sys" };
        assert_eq!(inf.kernel_driver_for(&section), Some(native));
        assert_eq!(inf.card_fit(VENDOR, 0x1234, 0), Some((Fit::Device, section)));
    }

    #[test]
    fn a_model_specific_inf_can_be_the_only_display_package() {
        let folder = std::env::temp_dir().join(format!("guesthouse-arm-infs-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("nv_dispig.INF"), TEXT).unwrap();
        let found = read_infs(&folder).unwrap();
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(found, [TEXT.as_bytes()]);
    }

    #[test]
    fn the_folder_gives_nv_dispi_first() {
        let folder = std::env::temp_dir().join(format!("guesthouse-infs-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        for (name, text) in [("nvlti.inf", "b"), (INF_NAME, "a"), ("nvaci.inf", "c"), ("x.dll", "d")] {
            fs::write(folder.join(name), text).unwrap();
        }
        let found = read_infs(&folder).unwrap();
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(found, [b"a".to_vec(), b"c".to_vec(), b"b".to_vec()]);
    }

    #[test]
    fn a_card_not_listed_has_no_section() {
        assert_eq!(inf().card_fit(VENDOR, 0x9999, 0), None);
    }

    #[test]
    fn values_come_from_every_list_of_the_section() {
        let values = inf().adapter_values("section_b", "C:\\Folder");
        assert_eq!(values["Number"], InfValue::Number(16));
        assert_eq!(values["Plain"], InfValue::Number(10));
        assert_eq!(values["Text"], InfValue::Text("C:\\Folder\\file.dll".into()));
        assert_eq!(values["Many"], InfValue::TextList(vec!["a".into(), "C:\\Folder\\b".into()]));
        assert!(!values.contains_key("Other"));
    }

    #[test]
    fn the_kernel_driver_is_the_service_that_is_a_driver() {
        assert_eq!(inf().kernel_driver(), Some("kernel.sys"));
        assert_eq!(Inf::parse(b"[services]\nServiceBinary = a.exe\n").kernel_driver(), None);
    }

    #[test]
    fn a_header_may_have_a_comment_after_it() {
        assert_eq!(section_header("[name] ; why"), Some("name"));
        assert_eq!(section_header("[name] other"), None);
    }
}
