//! The firmware files, which come from the distribution. Fedora's are named outright, as a machine's
//! settings file has to match the size of its firmware, and machines made here have those. Anywhere
//! else, QEMU's own descriptors say where a distribution put them.

use crate::disk_image::convert::convert;
use crate::disk_image::format::DiskFormat;
use crate::disk_image::header::{check_stands_alone, looks_like_qcow2, named, virtual_size};
use crate::failure::{Failure, Result};
use crate::writable_copy::OWNER_WRITES;
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const FEDORA_FOLDER: &str = "/usr/share/edk2/ovmf";
/// Where QEMU looks for descriptors, as its firmware.json says. A file in `/etc` stands in for one of
/// the same name in `/usr`, which is how an administrator adds their own. NixOS has nothing in
/// `/usr`, so its Guesthouse module puts its descriptors in `/etc`.
const DESCRIPTOR_FOLDERS: [&str; 2] = ["/usr/share/qemu/firmware", "/etc/qemu/firmware"];
const SECURE_BOOT: &str = "secure-boot";
const ENROLLED_KEYS: &str = "enrolled-keys";
const NEEDS_SMM: &str = "requires-smm";
/// Many times what a firmware for these machines keeps, which is less than 1 MiB.
pub(crate) const MOST_SETTINGS_BYTES: u64 = 16 << 20;
const QCOW2: &str = "qcow2";
const RAW: &str = "raw";
/// What a firmware volume, which a raw settings file begins with, says of itself, and where.
const VOLUME_MARK: [u8; 4] = *b"_FVH";
const VOLUME_MARK_AT: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    pub code: PathBuf,
    /// Goes with `code`.
    pub vars: PathBuf,
    /// The one with TPM drivers.
    pub code_secure: PathBuf,
    /// With Microsoft's keys, so Secure Boot is on. It goes with `code_secure`.
    pub vars_secure: PathBuf,
}

/// QEMU's word for a firmware file's format, which depends on the distribution.
pub fn format_of(file: &Path) -> &'static str {
    if file.extension().is_some_and(|name| name == QCOW2) { QCOW2 } else { RAW }
}

/// The format of a machine's settings file, which goes with the firmware `code`. It was made in the
/// same format, but one that has been on the native backend is raw whatever this PC's firmware is.
///
/// The guest's firmware writes the file, so what it holds only ever turns a qcow2 into raw, and never
/// the other way where the firmware is raw. One that names another file is given to QEMU as raw too:
/// Guesthouse makes none, so its guest wrote that header, and as raw no file it names is opened.
pub fn settings_format(code: &Path, settings: &Path) -> &'static str {
    let made_as = format_of(code);
    let names_a_file = || named(settings).map_or(true, |found| found.backing.is_some() || found.data_file);
    if made_as == QCOW2 && (begins_as_a_volume(settings) || names_a_file()) { RAW } else { made_as }
}

/// Writes a machine's settings file `to`, a new or an empty one, from the distribution's `template`. QEMU takes
/// it in the template's own format, and the native backend only raw.
pub fn make_settings(template: &Path, to: &Path, raw: bool) -> Result<()> {
    if raw && format_of(template) == QCOW2 {
        return settings_as_raw(template, to);
    }
    fs::copy(template, to)?;
    let_owner_write(to)
}

/// The distribution's is read-only, and so is a copy of it.
fn let_owner_write(file: &Path) -> Result<()> {
    let mut permissions = fs::metadata(file)?.permissions();
    permissions.set_mode(permissions.mode() | OWNER_WRITES);
    Ok(fs::set_permissions(file, permissions)?)
}

/// Refuses a settings file that is larger than any firmware's, itself or as the disk it says it is: its guest or
/// another PC can have written it, and it is written again in full.
pub(crate) fn check_settings_size(settings: &Path) -> Result<()> {
    let bytes = fs::metadata(settings)?.len().max(virtual_size(settings).unwrap_or(0));
    if bytes > MOST_SETTINGS_BYTES {
        return Err(Failure(format!(
            "{} is far larger than firmware settings can be.",
            settings.file_name().unwrap_or_default().display()
        )));
    }
    Ok(())
}

/// Writes a settings file that is a qcow2 again as a raw one, `to`, a new or an empty file. One that names
/// another file is refused before qemu-img opens it.
pub fn settings_as_raw(settings: &Path, to: &Path) -> Result<()> {
    check_stands_alone(settings)?;
    check_settings_size(settings)?;
    convert(settings, DiskFormat::Qcow2, to)?;
    let_owner_write(to)
}

fn begins_as_a_volume(file: &Path) -> bool {
    let mut start = [0; VOLUME_MARK_AT + VOLUME_MARK.len()];
    let read = File::open(file).and_then(|mut file| file.read_exact(&mut start));
    read.is_ok() && start[VOLUME_MARK_AT..] == VOLUME_MARK && !looks_like_qcow2(file)
}

/// The code and settings files of a descriptor, if it's split firmware for this kind of PC, with the
/// SMM the app's machines run with, and with or without Microsoft's keys as asked.
fn files_of(descriptor: &Value, with_keys: bool) -> Option<(PathBuf, PathBuf)> {
    let has = |list: &Value, word: &str| {
        list.as_array().is_some_and(|words| words.iter().any(|found| found == word))
    };
    let features = &descriptor["features"];
    let suits_this_pc = descriptor["targets"]
        .as_array()?
        .iter()
        .any(|target| target["architecture"] == "x86_64" && target["machines"].to_string().contains("q35"));
    let wanted = has(&descriptor["interface-types"], "uefi")
        && suits_this_pc
        && descriptor["mapping"]["device"] == "flash"
        && has(features, SECURE_BOOT)
        && has(features, NEEDS_SMM)
        && has(features, ENROLLED_KEYS) == with_keys;
    let mapping = &descriptor["mapping"];
    let file = |part: &str| mapping[part]["filename"].as_str().map(PathBuf::from);
    wanted.then(|| Some((file("executable")?, file("nvram-template")?))).flatten()
}

/// What the descriptors in `folders` say, a later folder's file standing in for an earlier one of the
/// same name. QEMU goes through them in name order, whichever folder each is in, and so does this.
fn from_descriptors(folders: &[&Path]) -> Option<Firmware> {
    let mut by_name: BTreeMap<OsString, PathBuf> = BTreeMap::new();
    for folder in folders {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            by_name.insert(entry.file_name(), entry.path());
        }
    }
    let descriptors: Vec<Value> =
        by_name.values().filter_map(|path| serde_json::from_slice(&fs::read(path).ok()?).ok()).collect();
    let first = |with_keys| descriptors.iter().find_map(|found| files_of(found, with_keys));
    let (code, vars) = first(false)?;
    // Arch ships no firmware with keys. A VM with no TPM never uses it, and one with a TPM gets
    // Secure Boot off.
    let (code_secure, vars_secure) = first(true).unwrap_or_else(|| (code.clone(), vars.clone()));
    Some(Firmware { code, vars, code_secure, vars_secure })
}

impl Firmware {
    pub fn fedora() -> Self {
        let file = |name: &str| Path::new(FEDORA_FOLDER).join(name);
        Self {
            code: file("OVMF_CODE.secboot.fd"),
            vars: file("OVMF_VARS.fd"),
            code_secure: file("OVMF_CODE_4M.secboot.qcow2"),
            vars_secure: file("OVMF_VARS_4M.secboot.qcow2"),
        }
    }
}

impl Default for Firmware {
    fn default() -> Self {
        let named = Self::fedora();
        if named.code.exists() {
            return named;
        }
        let folders = DESCRIPTOR_FOLDERS.map(Path::new);
        from_descriptors(&folders).unwrap_or(named)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    fn descriptor(code: &str, vars: &str, features: &str) -> String {
        format!(
            r#"{{"interface-types": ["uefi"],
                "mapping": {{"device": "flash", "mode": "split",
                  "executable": {{"filename": "{code}", "format": "raw"}},
                  "nvram-template": {{"filename": "{vars}", "format": "raw"}}}},
                "targets": [{{"architecture": "x86_64", "machines": ["pc-q35-*"]}}],
                "features": [{features}]}}"#
        )
    }

    #[test]
    fn debians_descriptors_give_its_firmware() {
        let scratch = Scratch::new();
        scratch.write(
            "firmware/40-secure-enrolled.json",
            descriptor(
                "/o/CODE.secboot.fd",
                "/o/VARS.ms.fd",
                r#""enrolled-keys", "requires-smm", "secure-boot""#,
            ),
        );
        scratch.write(
            "firmware/50-secure.json",
            descriptor("/o/CODE.secboot.fd", "/o/VARS.fd", r#""requires-smm", "secure-boot""#),
        );
        scratch.write("firmware/60-plain.json", descriptor("/o/CODE.fd", "/o/PLAIN.fd", ""));
        let found = from_descriptors(&[&scratch.path("firmware")]).unwrap();
        assert_eq!(found.code, Path::new("/o/CODE.secboot.fd"));
        assert_eq!(found.vars, Path::new("/o/VARS.fd"));
        assert_eq!(found.vars_secure, Path::new("/o/VARS.ms.fd"));
    }

    #[test]
    fn a_file_that_isnt_a_descriptor_is_passed_over() {
        let scratch = Scratch::new();
        let features = r#""enrolled-keys", "requires-smm", "secure-boot""#;
        scratch.write("firmware/40-keys.json", descriptor("/s/CODE", "/s/VARS.ms", features));
        let features = r#""requires-smm", "secure-boot""#;
        scratch.write("firmware/50-secure.json", descriptor("/s/CODE", "/s/VARS", features));
        scratch.write("firmware/60-plain.json", descriptor("/s/PLAIN", "/s/PLAIN_VARS", ""));
        scratch.write("firmware/70-not-json.json", "nothing");
        let found = from_descriptors(&[&scratch.path("firmware")]).unwrap();
        assert_eq!(found.vars, Path::new("/s/VARS"));
        assert_eq!(found.vars_secure, Path::new("/s/VARS.ms"));
        assert_eq!((format_of(&found.code), format_of(&found.code_secure)), ("raw", "raw"));
    }

    #[test]
    fn with_no_firmware_with_keys_the_plain_one_stands_in() {
        let scratch = Scratch::new();
        let features = r#""requires-smm", "secure-boot""#;
        scratch.write("firmware/50-secure.json", descriptor("/s/CODE", "/s/VARS", features));
        let found = from_descriptors(&[&scratch.path("firmware")]).unwrap();
        assert_eq!(found.vars_secure, Path::new("/s/VARS"));
        assert_eq!(from_descriptors(&[&scratch.path("nothing")]), None);
    }

    #[test]
    fn with_no_firmware_for_this_pc_there_is_no_answer() {
        let scratch = Scratch::new();
        scratch.write("firmware/10-other.json", descriptor("/o/C", "/o/V", "").replace("x86_64", "aarch64"));
        assert_eq!(from_descriptors(&[&scratch.path("firmware")]), None);
        assert_eq!(from_descriptors(&[&scratch.path("nowhere")]), None);
    }

    #[test]
    fn a_descriptor_in_etc_stands_in_for_the_one_of_its_name() {
        let scratch = Scratch::new();
        let secure = r#""requires-smm", "secure-boot""#;
        scratch.write("usr/50-secure.json", descriptor("/usr/CODE", "/usr/VARS", secure));
        scratch.write("etc/50-secure.json", descriptor("/etc/CODE", "/etc/VARS", secure));
        let keys = r#""enrolled-keys", "requires-smm", "secure-boot""#;
        scratch.write("usr/40-keys.json", descriptor("/usr/CODE", "/usr/VARS.ms", keys));
        let found = from_descriptors(&[&scratch.path("usr"), &scratch.path("etc")]).unwrap();
        assert_eq!((found.code, found.vars), ("/etc/CODE".into(), "/etc/VARS".into()));
        assert_eq!(found.vars_secure, Path::new("/usr/VARS.ms"));
    }

    #[test]
    fn descriptors_in_etc_alone_are_enough() {
        let scratch = Scratch::new();
        let secure = r#""requires-smm", "secure-boot""#;
        scratch.write("etc/50-secure.json", descriptor("/nix/store/o/CODE", "/nix/store/o/VARS", secure));
        let found = from_descriptors(&[&scratch.path("usr"), &scratch.path("etc")]).unwrap();
        assert_eq!(found.code, Path::new("/nix/store/o/CODE"));
    }

    #[test]
    fn the_format_is_in_the_name() {
        assert_eq!(format_of(Path::new("/o/CODE.secboot.qcow2")), "qcow2");
        assert_eq!(format_of(Path::new("/o/CODE.secboot.fd")), "raw");
    }

    /// A raw settings file as the firmware leaves it: sixteen zeros, its kind, its size, its mark.
    fn volume() -> Vec<u8> {
        let mut bytes = vec![0; 4096];
        bytes[16..32].fill(0x8d);
        bytes[VOLUME_MARK_AT..VOLUME_MARK_AT + VOLUME_MARK.len()].copy_from_slice(&VOLUME_MARK);
        bytes
    }

    fn qcow2(scratch: &Scratch, name: &str, options: &[&str]) -> PathBuf {
        let path = scratch.path(name);
        let made = std::process::Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2"])
            .args(options)
            .arg(&path)
            .arg("4M")
            .status();
        assert!(made.unwrap().success());
        path
    }

    #[test]
    fn a_settings_file_that_was_made_raw_is_raw_beside_qcow2_firmware() {
        let scratch = Scratch::new();
        let (code, raw_code) = (Path::new("/o/CODE.qcow2"), Path::new("/o/CODE.fd"));
        let raw = scratch.write("raw.fd", volume());
        assert_eq!(settings_format(code, &raw), "raw");
        // As the firmware's own is copied, whatever the copy is called.
        let own = qcow2(&scratch, "vars.fd", &[]);
        assert_eq!(settings_format(code, &own), "qcow2");
        assert_eq!(settings_format(code, &scratch.path("missing.fd")), "qcow2");
        assert_eq!(settings_format(raw_code, &raw), "raw");
    }

    #[test]
    fn a_settings_file_its_guest_wrote_never_has_another_file_opened() {
        let scratch = Scratch::new();
        let code = Path::new("/o/CODE.qcow2");
        let secret = scratch.write("secret", vec![1; 4096]).display().to_string();
        let backed = qcow2(&scratch, "backed.fd", &["-F", "raw", "-b", &secret]);
        assert_eq!(settings_format(code, &backed), "raw");
        let data = format!("data_file={}", scratch.path("data.raw").display());
        let external = qcow2(&scratch, "external.fd", &["-o", &data]);
        assert_eq!(settings_format(code, &external), "raw");
        // Raw firmware never has a settings file taken for a qcow2, whatever it begins with.
        let alone = qcow2(&scratch, "alone.fd", &[]);
        assert_eq!(settings_format(Path::new("/o/CODE.fd"), &alone), "raw");
    }
}
