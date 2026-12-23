// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The machine's disks as its options name them: `--disk`, `--disk-spec`, `--disk-controller` and
//! `--disk-cow`.

pub(super) mod pause;
#[cfg(target_os = "linux")]
pub(super) mod saves;

use std::path::PathBuf;

use crate::virtio::blk::BlockFlushMode;

/// Primary boot disk controller type attached at `00:02.0` (unless displaced by `--pvg-slot`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum DiskController {
    #[default]
    Virtio,
    Nvme,
    /// An AHCI controller of its own with a SATA disk, on Linux alone. Slower than the others, and what a
    /// guest that was installed on such a disk finds its system on.
    Sata,
}

impl DiskController {
    /// Parse a `--disk-controller` value (`"virtio"`, `"nvme"` or `"sata"`).
    pub fn parse(v: &str) -> Result<Self, String> {
        match v.trim().to_ascii_lowercase().as_str() {
            "virtio" | "virtio-blk" => Ok(Self::Virtio),
            "nvme" => Ok(Self::Nvme),
            "sata" if cfg!(target_os = "linux") => Ok(Self::Sata),
            other => Err(format!("invalid --disk-controller '{other}' (expected virtio or nvme)")),
        }
    }
}

/// Copy-on-write throwaway disk backing mode (`--disk-cow <off|auto|reflink|overlay>`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum DiskCowMode {
    /// Open raw disk images directly without copy-on-write isolation.
    #[default]
    Off,
    /// Prefer filesystem reflink extent cloning (`FICLONE`), falling back to a sparse CoW overlay.
    Auto,
    /// Require filesystem reflink extent cloning (`FICLONE`); fail if unsupported.
    Reflink,
    /// Force an unlinked sparse userspace CoW overlay over a read-only base image.
    Overlay,
}

impl DiskCowMode {
    /// Parse a `--disk-cow` value (`"off"`, `"auto"`, `"reflink"`, or `"overlay"`).
    pub fn parse(v: &str) -> Result<Self, String> {
        match v.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "none" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "reflink" => Ok(Self::Reflink),
            "overlay" => Ok(Self::Overlay),
            other => Err(format!("invalid --disk-cow '{other}' (expected off, auto, reflink, or overlay)")),
        }
    }
}

/// What a [`HandedDrive`]'s descriptor is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandedDriveKind {
    /// A whole drive's block device, opened `O_RDWR | O_EXCL | O_DIRECT`.
    Block,
    /// A socket to the NBD server of a disk made around some of a drive's partitions.
    Nbd,
}

/// A drive of the host's that the launcher opened and left open for the VMM, which could not open it
/// itself. It is the drive itself: a throwaway mode and a flush mode are for images and leave it alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandedDrive {
    pub fd: i32,
    pub kind: HandedDriveKind,
}

/// Per-disk attachment specification (`--disk <path>` or `--disk-spec <json>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskSpec {
    /// The image, or empty for a [`Self::handed`] drive.
    pub path: PathBuf,
    pub handed: Option<HandedDrive>,
    pub read_only: bool,
    /// Explicit per-disk controller (`None` inherits `MachineConfig::disk_controller`).
    pub controller: Option<DiskController>,
    /// Optional explicit serial (`None` uses `cfg.disk_serial` for primary, `extra{idx}` for extras).
    pub serial: Option<String>,
    /// This disk's own throwaway mode (`None` inherits `MachineConfig::disk_cow`). A throwaway machine's
    /// other disks keep what is written to them, so the machine's mode alone can't say it.
    pub cow: Option<DiskCowMode>,
    /// This disk's own flush mode (`None` inherits `MachineConfig::disk_flush`).
    pub flush: Option<BlockFlushMode>,
    /// The file with no name a throwaway run writes to, left open by the launcher. It is empty at first, and
    /// has what the run wrote so far when the launcher starts the machine again within the same run.
    pub scratch_fd: Option<i32>,
}

impl DiskSpec {
    /// Construct a read-write disk inheriting `MachineConfig::disk_controller`.
    pub fn from_path(path: PathBuf) -> Self {
        Self {
            path,
            handed: None,
            read_only: false,
            controller: None,
            serial: None,
            cow: None,
            flush: None,
            scratch_fd: None,
        }
    }

    /// Resolve the concrete controller for this disk given the VM default `default`.
    #[inline]
    pub fn effective_controller(&self, default: DiskController) -> DiskController {
        self.controller.unwrap_or(default)
    }

    /// Parse a `--disk-spec` value, one JSON object.
    pub(super) fn parse(raw: &str) -> Result<Self, String> {
        #[derive(serde::Deserialize)]
        struct DiskSpecJson {
            #[serde(default)]
            path: String,
            fd: Option<i32>,
            kind: Option<String>,
            #[serde(default)]
            read_only: bool,
            controller: Option<String>,
            serial: Option<String>,
            cow: Option<String>,
            flush: Option<String>,
            scratch_fd: Option<i32>,
        }

        let parsed: DiskSpecJson =
            serde_json::from_str(raw).map_err(|e| format!("invalid --disk-spec JSON: {e}"))?;
        let handed = match (parsed.fd, parsed.kind.as_deref()) {
            (None, None) => None,
            (Some(fd), Some("block")) => Some(HandedDrive { fd, kind: HandedDriveKind::Block }),
            (Some(fd), Some("nbd")) => Some(HandedDrive { fd, kind: HandedDriveKind::Nbd }),
            _ => {
                return Err(
                    "invalid --disk-spec: 'fd' needs a 'kind' of block or nbd, and only it".to_string()
                );
            }
        };
        if parsed.path.is_empty() && handed.is_none() {
            return Err("invalid --disk-spec: 'path' must not be empty".to_string());
        }
        let controller = match parsed.controller {
            None => DiskController::Virtio,
            Some(ref name) => DiskController::parse(name).map_err(|_| {
                format!("invalid --disk-spec controller '{name}' (expected virtio-blk or nvme)")
            })?,
        };
        if let Some(ref serial) = parsed.serial
            && serial.trim().is_empty()
        {
            return Err("invalid --disk-spec: 'serial' must not be empty".to_string());
        }
        let cow = parsed.cow.as_deref().map(DiskCowMode::parse).transpose()?;
        let flush = parsed.flush.as_deref().map(BlockFlushMode::parse).transpose()?;
        if handed.is_some() && (cow.is_some() || flush.is_some()) {
            return Err(
                "invalid --disk-spec: 'cow' and 'flush' are for an image, not a host drive".to_string()
            );
        }
        let throwaway = cow.is_some_and(|cow| cow != DiskCowMode::Off) && !parsed.read_only;
        if parsed.scratch_fd.is_some() && !throwaway {
            return Err("invalid --disk-spec: 'scratch_fd' is for a disk with a 'cow'".to_string());
        }
        Ok(Self {
            path: PathBuf::from(parsed.path),
            handed,
            read_only: parsed.read_only,
            controller: Some(controller),
            serial: parsed.serial,
            cow,
            flush,
            scratch_fd: parsed.scratch_fd,
        })
    }
}

/// Refuses what a Mac host doesn't do with a disk, before one is opened. A guest whose disk was to be thrown
/// away would write to the image itself, and one whose writes were to be flushed would not have them so.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
pub(super) fn refuse_what_only_linux_does(disks: &[DiskSpec], cow: DiskCowMode) -> Result<(), String> {
    let throwaway = |cow: DiskCowMode| cow != DiskCowMode::Off;
    let asked = [
        ("--disk-cow", throwaway(cow)),
        ("--disk-spec 'cow'", disks.iter().any(|disk| disk.cow.is_some_and(throwaway))),
        ("--disk-spec 'flush'", disks.iter().any(|disk| disk.flush.is_some())),
        ("--disk-spec 'scratch_fd'", disks.iter().any(|disk| disk.scratch_fd.is_some())),
        ("--disk-spec 'fd'", disks.iter().any(|disk| disk.handed.is_some())),
    ];
    match asked.iter().find(|(_, asked)| *asked) {
        Some((option, _)) => Err(format!("{option} is only there on Linux")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mac_refuses_a_disk_it_would_treat_otherwise_than_asked() {
        let refused = |spec: &str, cow| {
            refuse_what_only_linux_does(&[DiskSpec::parse(spec).unwrap()], cow).err().unwrap_or_default()
        };
        // What the Mac app gives, and what says no more than what a Mac does anyway.
        for spec in [
            r#"{"path":"/vm/a.raw","read_only":true,"controller":"virtio-blk","serial":"extra1"}"#,
            r#"{"path":"/vm/a.raw","read_only":false,"controller":"nvme","serial":"extra2"}"#,
            r#"{"path":"/vm/a.raw","cow":"off"}"#,
        ] {
            assert_eq!(refused(spec, DiskCowMode::Off), "", "{spec}");
        }
        assert_eq!(
            refuse_what_only_linux_does(&[DiskSpec::from_path("/a".into())], DiskCowMode::Off),
            Ok(())
        );
        for (spec, option) in [
            (r#"{"path":"/vm/a.raw","cow":"auto"}"#, "'cow'"),
            (r#"{"path":"/vm/a.raw","cow":"auto","read_only":true}"#, "'cow'"),
            (r#"{"path":"/vm/a.raw","flush":"full"}"#, "'flush'"),
            (r#"{"fd":40,"kind":"block","serial":"a"}"#, "'fd'"),
        ] {
            assert!(refused(spec, DiskCowMode::Off).contains(option), "{spec}");
        }
        assert!(refused(r#"{"path":"/vm/a.raw"}"#, DiskCowMode::Auto).contains("--disk-cow"));
    }

    #[test]
    fn a_sata_disk_is_for_linux_hosts() {
        let spec = DiskSpec::parse(r#"{"path":"/vm/d.raw","controller":"sata"}"#);
        assert_eq!(spec.is_ok(), cfg!(target_os = "linux"));
        assert_eq!(DiskController::parse("sata").is_ok(), cfg!(target_os = "linux"));
    }

    #[test]
    fn a_disk_says_its_own_throwaway_and_flush_mode() {
        let spec = r#"{"path":"/vm/d.raw","controller":"nvme","cow":"overlay","flush":"none"}"#;
        let disk = DiskSpec::parse(spec).unwrap();
        assert_eq!((disk.cow, disk.flush), (Some(DiskCowMode::Overlay), Some(BlockFlushMode::None)));
        let plain = DiskSpec::parse(r#"{"path":"/vm/d.raw"}"#).unwrap();
        assert_eq!((plain.cow, plain.flush), (None, None), "the machine's own modes");
        for wrong in [
            r#"{"path":"/vm/d.raw","cow":"qcow2"}"#,
            r#"{"path":"/vm/d.raw","flush":"sometimes"}"#,
            r#"{"fd":40,"kind":"block","serial":"a","cow":"auto"}"#,
            r#"{"fd":40,"kind":"block","serial":"a","flush":"none"}"#,
            r#"{"path":"/vm/d.raw","scratch_fd":50}"#,
            r#"{"path":"/vm/d.raw","cow":"off","scratch_fd":50}"#,
            r#"{"path":"/vm/d.raw","cow":"auto","read_only":true,"scratch_fd":50}"#,
        ] {
            assert!(DiskSpec::parse(wrong).is_err(), "{wrong}");
        }
    }
}
