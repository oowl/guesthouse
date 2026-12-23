//! The adapter's registry values, which apps look up to find their drivers.

use crate::inf::{Inf, InfValue, card_section_for};
use crate::profile::GuestArch;
use guesthouse_backend::guest_text::{utf16_list, utf16_zero};
use guesthouse_backend::{PciCard, Refusal, RegistryName, RegistryValue};
use guesthouse_messages::registry::{TYPE_NUMBER, TYPE_STRING, TYPE_STRING_LIST};
use std::collections::HashMap;

/// Where the guest finds the driver, which it translates to the host driver store. The files must
/// be there, and the guest setup puts them there.
pub const DRIVER_STORE: &str = "C:\\Windows\\System32\\DriverStore\\FileRepository\\nv_dispi.inf_amd64_gpupv";

/// The same folder as the guest sees it, for a lookup the guest does not translate.
const HOST_DRIVER_STORE: &str =
    "C:\\Windows\\System32\\HostDriverStore\\FileRepository\\nv_dispi.inf_amd64_gpupv";

const ARM_DRIVER_STORE: &str = "C:\\Windows\\System32\\DriverStore\\FileRepository\\nv_dispi.inf_arm64_gpupv";
const ARM_HOST_DRIVER_STORE: &str =
    "C:\\Windows\\System32\\HostDriverStore\\FileRepository\\nv_dispi.inf_arm64_gpupv";

fn store(arch: GuestArch) -> &'static str {
    match arch {
        GuestArch::X86_64 => DRIVER_STORE,
        GuestArch::Aarch64 => ARM_DRIVER_STORE,
    }
}

/// Where NGX, which runs DLSS, finds its files. The INF puts it under the driver's service key as
/// the driver's own folder. The guest asks for it with no translate flag, so it gets the folder as
/// the guest sees it. Not yet tried in a guest: if the guest rewrites service-key paths anyway,
/// NGX would see a doubled path, and this should be DRIVER_STORE instead.
const NGX_PATH: &str = "ngxcore\\ngxpath";

/// What apps look up. DXCore reads the first to learn that an adapter does graphics, and the
/// Vulkan, OpenGL and OpenCL loaders find their drivers by the others.
const VALUES: [&str; 13] = [
    "DXCoreAttributes",
    "VulkanDriverName",
    "VulkanDriverNameWoW",
    "VulkanImplicitLayers",
    "VulkanImplicitLayersWow",
    "OpenGLDriverName",
    "OpenGLDriverNameWoW",
    "OpenGLVersion",
    "OpenGLVersionWoW",
    "OpenGLFlags",
    "OpenGLFlagsWoW",
    "OpenCLDriverName",
    "OpenCLDriverNameWow",
];

fn registry_form(value: InfValue) -> (u32, Vec<u8>) {
    match value {
        InfValue::Number(number) => (TYPE_NUMBER, number.to_le_bytes().to_vec()),
        InfValue::Text(text) => (TYPE_STRING, utf16_zero(&text)),
        InfValue::TextList(list) => (TYPE_STRING_LIST, utf16_list(&list)),
    }
}

/// The values, by lower-case name, as registry names ignore case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdapterRegistry {
    values: HashMap<String, (u32, Vec<u8>)>,
    kernel_driver: String,
    arch: GuestArch,
    user_drivers: [Vec<String>; 2],
}

impl AdapterRegistry {
    /// Reads the adapter values from the package for this card. The subsystem
    /// selects a laptop model and follows the INF's ordering.
    pub fn from_infs(infs: &[Inf], card: &PciCard, subsystem: u32) -> Result<Self, Refusal> {
        Self::for_guest(infs, card, subsystem, None)
    }

    /// Select only install sections for this guest. ARM64 drivers can omit
    /// the WoW entries when the package has no 32-bit components.
    pub fn for_guest(
        infs: &[Inf],
        card: &PciCard,
        subsystem: u32,
        arch: Option<GuestArch>,
    ) -> Result<Self, Refusal> {
        let (inf, section, arch) = card_section_for(infs, card.vendor, card.device, subsystem, arch)
            .ok_or_else(|| {
                Refusal(format!("The driver's INFs do not list this card ({:04x}).", card.device))
            })?;
        let mut found: HashMap<_, _> = inf
            .adapter_values(&section, store(arch))
            .into_iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value))
            .collect();
        let mut values = HashMap::new();
        for name in VALUES {
            let key = name.to_ascii_lowercase();
            match found.remove(&key) {
                Some(value) => {
                    values.insert(key, registry_form(value));
                }
                None if arch == GuestArch::Aarch64 && key.ends_with("wow") => {}
                None => return Err(Refusal(format!("The driver's INF does not give {name} for this card."))),
            }
        }
        let no_driver = || Refusal("The driver's INF names no kernel driver.".to_owned());
        let kernel_driver = inf.kernel_driver_for(&section).ok_or_else(no_driver)?.to_owned();
        let user_drivers =
            ["usermodedrivername", "usermodedrivernamewow"].map(|key| match found.remove(key) {
                Some(InfValue::TextList(drivers)) => drivers,
                Some(InfValue::Text(driver)) => vec![driver],
                _ => Vec::new(),
            });
        Ok(Self { values, kernel_driver, arch, user_drivers })
    }

    pub(super) fn driver_store(&self) -> &'static str {
        store(self.arch)
    }

    /// The INF's UserModeDriverName list is indexed by KMTUMDVERSION.
    /// Keep the established x64 and WoW loader names on existing packages.
    pub(super) fn user_driver(&self, wow: bool, version: usize) -> Option<&str> {
        if self.arch == GuestArch::X86_64 {
            return None;
        }
        let names = &self.user_drivers[usize::from(wow)];
        let path = names.get(version).or_else(|| names.last())?;
        let file = path.rsplit('\\').next()?;
        (file.to_ascii_lowercase().ends_with(".dll")
            && file.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')))
        .then_some(file)
    }

    pub fn lookup(&self, name: &RegistryName) -> Option<RegistryValue> {
        let folder = self.driver_store();
        match name {
            RegistryName::DriverStorePath => {
                Some(RegistryValue { value_type: None, bytes: utf16_zero(folder) })
            }
            RegistryName::DriverImagePath => {
                let path = format!("{folder}\\{}", self.kernel_driver);
                Some(RegistryValue { value_type: None, bytes: utf16_zero(&path) })
            }
            RegistryName::Value(name) if name == NGX_PATH => {
                let host = match self.arch {
                    GuestArch::X86_64 => HOST_DRIVER_STORE,
                    GuestArch::Aarch64 => ARM_HOST_DRIVER_STORE,
                };
                Some(RegistryValue { value_type: Some(TYPE_STRING), bytes: utf16_zero(host) })
            }
            RegistryName::Value(name) => self.values.get(name).map(|(value_type, bytes)| RegistryValue {
                value_type: Some(*value_type),
                bytes: bytes.clone(),
            }),
        }
    }

    /// The raw bytes of a value.
    pub fn bytes(&self, name: &str) -> Option<&[u8]> {
        self.values.get(name).map(|(_, bytes)| bytes.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: PciCard = PciCard { vendor: 0x10DE, device: 0x1234, revision: 1 };

    fn inf_text() -> String {
        let mut text = String::from(
            "[NVIDIA_Devices.NTamd64.10.0]\n%A% = Section, PCI\\VEN_10DE&DEV_1234\n[section]\nAddReg = values\n[values]\n",
        );
        for name in VALUES {
            let line = match name {
                "VulkanImplicitLayers" => format!("HKR,,{name},%REG_MULTI_SZ%,\"%13%\\a\",\"b\"\n"),
                _ if name.starts_with("OpenGLV") || name.starts_with("OpenGLF") => {
                    format!("HKR,,{name},%REG_DWORD%,0x2\n")
                }
                _ => format!("HKR,,{name},%REG_SZ%,\"%13%\\file\"\n"),
            };
            text.push_str(&line);
        }
        text.push_str("[services]\nServiceBinary = %13%\\kernel.sys\n");
        text
    }

    fn registry() -> AdapterRegistry {
        AdapterRegistry::from_infs(&[Inf::parse(inf_text().as_bytes())], &CARD, 0).unwrap()
    }

    #[test]
    fn a_text_value_ends_in_a_zero_and_names_the_guests_folder() {
        let value = registry().lookup(&RegistryName::Value("vulkandrivername".into())).unwrap();
        assert_eq!(value.value_type, Some(TYPE_STRING));
        assert_eq!(value.bytes, utf16_zero(&format!("{DRIVER_STORE}\\file")));
    }

    #[test]
    fn a_list_ends_in_two_zeros() {
        let value = registry().lookup(&RegistryName::Value("vulkanimplicitlayers".into())).unwrap();
        assert_eq!(value.value_type, Some(TYPE_STRING_LIST));
        assert_eq!(value.bytes[value.bytes.len() - 4..], [0; 4]);
    }

    #[test]
    fn arm64_only_installations_can_omit_wow_files() {
        let text = inf_text().replace("NTamd64", "NTarm64");
        let text =
            text.lines().filter(|line| !line.to_lowercase().contains("wow")).collect::<Vec<_>>().join("\n");
        let infs = [Inf::parse(text.as_bytes())];
        assert!(AdapterRegistry::for_guest(&infs, &CARD, 0, Some(GuestArch::X86_64)).is_err());
        let registry = AdapterRegistry::from_infs(&infs, &CARD, 0).unwrap();
        assert!(registry.bytes("opengldrivernamewow").is_none());
        assert_eq!(
            registry.bytes("opengldrivername").unwrap(),
            utf16_zero(&format!("{ARM_DRIVER_STORE}\\file"))
        );
        let ngx = registry.lookup(&RegistryName::Value(NGX_PATH.into())).unwrap();
        assert_eq!(ngx.bytes, utf16_zero(ARM_HOST_DRIVER_STORE));
    }

    #[test]
    fn a_missing_value_refuses_and_says_which() {
        let text = inf_text().replace("OpenCLDriverNameWow", "Other");
        let error = AdapterRegistry::from_infs(&[Inf::parse(text.as_bytes())], &CARD, 0).unwrap_err();
        assert!(error.0.contains("OpenCLDriverNameWow"));
    }

    #[test]
    fn a_card_not_in_the_inf_refuses() {
        let card = PciCard { device: 0x9999, ..CARD };
        assert!(AdapterRegistry::from_infs(&[Inf::parse(inf_text().as_bytes())], &card, 0).is_err());
    }

    #[test]
    fn ngx_finds_its_files_in_the_guests_folder() {
        let value = registry().lookup(&RegistryName::Value("ngxcore\\ngxpath".into())).unwrap();
        assert_eq!(value.value_type, Some(TYPE_STRING));
        assert_eq!(value.bytes, utf16_zero(HOST_DRIVER_STORE));
    }

    #[test]
    fn the_paths_have_no_type_to_match() {
        let value = registry().lookup(&RegistryName::DriverImagePath).unwrap();
        assert_eq!(value.value_type, None);
        assert_eq!(value.bytes, utf16_zero(&format!("{DRIVER_STORE}\\kernel.sys")));
    }
}
