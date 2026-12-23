//! FEX, which runs x86-64 programs: its system-wide rule that sends them to Kosmodrom
//! (`/usr/share/fex-emu/Config.json`, kosm-mesa's `fex on|off`), and its Vulkan thunk for single
//! programs, which is the account's own: `~/.fex-emu/AppConfig/NAME.json` names a thunk file and the
//! aarch64 driver file. A file of that name this panel did not write is left alone.

use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Kosmodrom's driver files for both architectures, as `VK_DRIVER_FILES` names them. Not their
/// folder: Steam's container opens each entry as a file.
pub const ICD: &str = "/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.x86_64.json:/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json";
pub const ICD_ARM: &str = "/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json";
pub const ICD_X86: &str = "/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.x86_64.json";
/// kosm-mesa's script for the rule, which only root runs.
pub const SCRIPT: &str = "/usr/lib/kosm-mesa/fex";
pub const CONFIG: &str = "/usr/share/fex-emu/Config.json";
/// The rule as kosm-mesa's script writes it, and as it knows its own again.
const RULE: &str = r#"{"Config":{"Env":"VK_DRIVER_FILES=/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.x86_64.json:/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json"}}"#;
/// The rule of an older kosm-mesa, which named the folder. The script knows it as its own too.
const LEGACY_RULE: &str = r#"{"Config":{"Env":"VK_DRIVER_FILES=/opt/kosm-mesa/share/vulkan/icd.d"}}"#;

/// What FEX's system-wide configuration says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    On,
    Off,
    /// A Config.json that is not kosm-mesa's, which its script leaves as it is.
    Own,
}

/// The rule in `config`'s text (`None`: no such file), told as kosm-mesa's script tells it.
pub fn rule_of(config: Option<&str>) -> Rule {
    match config.map(|text| text.trim_end_matches('\n')) {
        None => Rule::Off,
        Some(RULE) | Some(LEGACY_RULE) => Rule::On,
        Some(_) => Rule::Own,
    }
}

/// The rule in the file at `path`, as kosm-mesa's script sees it: a link, or a file that can't be
/// read, is not kosm-mesa's.
pub fn rule_of_path(path: &Path) -> Rule {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Rule::Off,
        Ok(meta) if meta.file_type().is_file() => match fs::read_to_string(path) {
            Ok(text) => rule_of(Some(&text)),
            Err(_) => Rule::Own,
        },
        _ => Rule::Own,
    }
}

/// Whether `name` is a program's file name as FEX names its AppConfig: a letter or digit, then
/// letters, digits and `. _ + -`, 128 at most.
pub fn program_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
        && name.len() <= 128
}

/// A program with a thunk in its AppConfig.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thunk {
    pub name: String,
    /// Written by this panel, so it may take it away.
    pub ours: bool,
}

/// The account's FEX folder, `~/.fex-emu`.
pub struct Home(pub PathBuf);

impl Home {
    pub fn of_account() -> Home {
        Home(PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".fex-emu"))
    }

    fn app_config(&self) -> PathBuf {
        self.0.join("AppConfig")
    }

    pub fn app_file(&self, name: &str) -> PathBuf {
        self.app_config().join(format!("{name}.json"))
    }

    /// The thunk file every program's AppConfig of ours names: Vulkan alone.
    fn thunk_file(&self) -> PathBuf {
        self.0.join("guesthouse-vulkan-thunk.json")
    }

    fn thunk_db() -> Value {
        json!({"ThunksDB": {"Vulkan": 1}})
    }

    /// What this panel writes for a program, and knows its own file by.
    fn app(&self) -> Value {
        json!({"Config": {
            "ThunkConfig": self.thunk_file().to_string_lossy(),
            "HostEnv": format!("VK_DRIVER_FILES={ICD_ARM}"),
        }})
    }

    fn is_ours(&self, path: &Path) -> bool {
        read_json(path) == Some(self.app())
    }

    /// The programs whose AppConfig has a thunk, by name.
    pub fn thunks(&self) -> Vec<Thunk> {
        let mut found: Vec<Thunk> = fs::read_dir(self.app_config())
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let name = path.file_name()?.to_str()?.strip_suffix(".json")?.to_owned();
                let data = read_json(&path)?;
                if data == self.app() {
                    return Some(Thunk { name, ours: true });
                }
                let theirs = data.as_object()?.get("Config")?.to_string().contains("ThunkConfig");
                theirs.then_some(Thunk { name, ours: false })
            })
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found
    }

    /// Gives `name` the thunk. `Err` says why not, in words for the window.
    pub fn add_thunk(&self, name: &str) -> Result<(), String> {
        let path = self.app_file(name);
        if path.exists() && !self.is_ours(&path) {
            return Err(format!(
                "{} is there already and is not this panel's: it is left as it is.",
                path.display()
            ));
        }
        let written = (|| {
            if read_json(&self.thunk_file()) != Some(Self::thunk_db()) {
                write_json(&self.thunk_file(), &Self::thunk_db())?;
            }
            write_json(&path, &self.app())
        })();
        written.map_err(|e| format!("Not changed: {e}"))
    }

    /// Takes the thunk from `name`, when its file is this panel's. Whether it did.
    pub fn remove_thunk(&self, name: &str) -> bool {
        let path = self.app_file(name);
        self.is_ours(&path) && fs::remove_file(path).is_ok()
    }
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// Written beside the file and renamed into place, so FEX never reads half of one.
fn write_json(path: &Path, data: &Value) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".new");
    fs::write(&temp, format!("{data}\n"))?;
    fs::rename(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A FEX folder of the test's own.
    fn home(test: &str) -> Home {
        let folder = std::env::temp_dir().join(format!("kosm-panel-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        Home(folder.join(".fex-emu"))
    }

    #[test]
    fn a_thunk_is_written_as_fex_reads_it_and_taken_away_again() {
        let home = home("thunk");
        assert_eq!(home.add_thunk("cs2"), Ok(()));
        let thunk_file = home.0.join("guesthouse-vulkan-thunk.json");
        assert_eq!(read_json(&thunk_file), Some(json!({"ThunksDB": {"Vulkan": 1}})));
        assert_eq!(
            read_json(&home.app_file("cs2")),
            Some(json!({"Config": {
                "ThunkConfig": thunk_file.to_str().unwrap(),
                "HostEnv": "VK_DRIVER_FILES=/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json",
            }}))
        );
        assert_eq!(home.thunks(), [Thunk { name: "cs2".into(), ours: true }]);
        // Once more is the same file.
        assert_eq!(home.add_thunk("cs2"), Ok(()));
        assert!(home.remove_thunk("cs2"));
        assert!(!home.app_file("cs2").exists());
        assert!(home.thunks().is_empty());
        let _ = fs::remove_dir_all(home.0.parent().unwrap());
    }

    #[test]
    fn a_file_the_panel_did_not_write_is_left_alone() {
        let home = home("theirs");
        let own = r#"{"Config": {"ThunkConfig": "/home/me/thunks.json", "Multiblock": "1"}}"#;
        let plain = r#"{"Config": {"Multiblock": "1"}}"#;
        fs::create_dir_all(home.app_file("x").parent().unwrap()).unwrap();
        fs::write(home.app_file("game"), own).unwrap();
        fs::write(home.app_file("tool"), plain).unwrap();
        fs::write(home.app_file("broken"), "{").unwrap();

        // Only the one with a thunk is listed, and as someone else's.
        assert_eq!(home.thunks(), [Thunk { name: "game".into(), ours: false }]);
        for name in ["game", "tool", "broken"] {
            assert!(home.add_thunk(name).unwrap_err().contains("is not this panel's"), "{name}");
            assert!(!home.remove_thunk(name), "{name}");
        }
        assert_eq!(fs::read_to_string(home.app_file("game")).unwrap(), own);
        assert_eq!(fs::read_to_string(home.app_file("tool")).unwrap(), plain);
        assert_eq!(fs::read_to_string(home.app_file("broken")).unwrap(), "{");
        let _ = fs::remove_dir_all(home.0.parent().unwrap());
    }

    #[test]
    fn the_python_panels_file_is_known_as_ours() {
        let home = home("python");
        let thunk_file = home.0.join("guesthouse-vulkan-thunk.json");
        // json.dump's spacing, and the keys in its order.
        let text = format!(
            "{{\"Config\": {{\"ThunkConfig\": \"{}\", \"HostEnv\": \"VK_DRIVER_FILES={ICD_ARM}\"}}}}\n",
            thunk_file.display()
        );
        fs::create_dir_all(home.app_file("x").parent().unwrap()).unwrap();
        fs::write(home.app_file("cs2"), text).unwrap();
        assert_eq!(home.thunks(), [Thunk { name: "cs2".into(), ours: true }]);
        assert!(home.remove_thunk("cs2"));
        let _ = fs::remove_dir_all(home.0.parent().unwrap());
    }

    #[test]
    fn the_rule_is_kosm_mesas_only_when_it_is_exactly_that() {
        assert_eq!(rule_of(None), Rule::Off);
        assert_eq!(rule_of(Some(&format!("{RULE}\n"))), Rule::On);
        assert_eq!(rule_of(Some(RULE)), Rule::On);
        assert_eq!(rule_of(Some(&format!("{LEGACY_RULE}\n"))), Rule::On);
        assert_eq!(rule_of(Some(LEGACY_RULE)), Rule::On);
        // The same JSON with other spacing is a file kosm-mesa's script would not take away.
        assert_eq!(
            rule_of(Some(
                r#"{"Config": {"Env": "VK_DRIVER_FILES=/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.x86_64.json:/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json"}}"#
            )),
            Rule::Own
        );
        assert_eq!(
            rule_of(Some(r#"{"Config": {"Env": "VK_DRIVER_FILES=/opt/kosm-mesa/share/vulkan/icd.d"}}"#)),
            Rule::Own
        );
        assert_eq!(rule_of(Some(r#"{"Config":{"TSOEnabled":"0"}}"#)), Rule::Own);
        assert_eq!(rule_of(Some("")), Rule::Own);
    }

    #[test]
    fn a_link_or_a_folder_in_the_rules_place_is_not_ours() {
        let dir = std::env::temp_dir().join(format!("kosm-panel-rule-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let conf = dir.join("Config.json");
        assert_eq!(rule_of_path(&conf), Rule::Off);

        fs::write(&conf, format!("{RULE}\n")).unwrap();
        assert_eq!(rule_of_path(&conf), Rule::On);

        fs::write(&conf, format!("{LEGACY_RULE}\n")).unwrap();
        assert_eq!(rule_of_path(&conf), Rule::On);

        fs::write(&conf, r#"{"Config":{"TSOEnabled":"0"}}"#).unwrap();
        assert_eq!(rule_of_path(&conf), Rule::Own);

        let target = dir.join("target.json");
        fs::write(&target, format!("{RULE}\n")).unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(rule_of_path(&link), Rule::Own);

        let broken = dir.join("broken.json");
        std::os::unix::fs::symlink(dir.join("missing.json"), &broken).unwrap();
        assert_eq!(rule_of_path(&broken), Rule::Own);

        assert_eq!(rule_of_path(&dir), Rule::Own);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_programs_name_is_a_file_name_fex_knows() {
        for good in ["cs2", "vkcube", "hl2_linux", "game.x86_64", "7z", "a+b-c"] {
            assert!(program_name(good), "{good}");
        }
        for bad in ["", ".hidden", "-x", "a/b", "a b", "ä", &"x".repeat(129)] {
            assert!(!program_name(bad), "{bad}");
        }
    }
}
