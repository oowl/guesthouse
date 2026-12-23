// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! `--virtio-serial` and `--virtio-serial-port`.

use std::path::{Path, PathBuf};

/// The most named ports of one device: QEMU's 31, which a machine's 30 plugin ports and its clipboard
/// fill.
const MOST_PORTS: usize = 31;
/// The guest makes a device's name of it.
const LONGEST_NAME: usize = 127;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerialPortSpec {
    pub name: String,
    pub socket: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VirtioSerialConfig {
    /// The controller, even with no port on it.
    pub controller: bool,
    pub ports: Vec<SerialPortSpec>,
}

impl VirtioSerialConfig {
    pub fn enabled(&self) -> bool {
        self.controller || !self.ports.is_empty()
    }

    /// Takes `flag` and its value if it is one of this device's.
    pub(crate) fn take_flag(
        &mut self,
        flag: &str,
        values: &mut dyn Iterator<Item = String>,
    ) -> Result<bool, String> {
        if !matches!(flag, "--virtio-serial" | "--virtio-serial-port") {
            return Ok(false);
        }
        let value = values.next().ok_or_else(|| format!("missing value for {flag}"))?;
        if flag == "--virtio-serial" {
            self.controller = match value.as_str() {
                "0" => false,
                "1" => true,
                other => return Err(format!("invalid --virtio-serial '{other}' (expected 0 or 1)")),
            };
        } else {
            let (name, socket) = value
                .split_once('=')
                .ok_or_else(|| format!("invalid --virtio-serial-port '{value}' (expected name=socket)"))?;
            self.ports.push(SerialPortSpec { name: name.to_owned(), socket: PathBuf::from(socket) });
        }
        Ok(true)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.enabled() && !cfg!(target_os = "linux") {
            return Err("--virtio-serial is only served on Linux".to_string());
        }
        if self.ports.len() > MOST_PORTS {
            return Err(format!("at most {MOST_PORTS} --virtio-serial-port"));
        }
        for (at, port) in self.ports.iter().enumerate() {
            let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
            if port.name.is_empty() || port.name.len() > LONGEST_NAME || !port.name.chars().all(allowed) {
                return Err(format!(
                    "--virtio-serial-port name '{}' must be 1..={LONGEST_NAME} letters, digits, '.', '-' or '_'",
                    port.name.escape_default()
                ));
            }
            if port.socket.as_os_str().is_empty() {
                return Err(format!("--virtio-serial-port {} has no socket", port.name));
            }
            if self.ports[..at].iter().any(|other| other.name == port.name || other.socket == port.socket) {
                return Err(format!("--virtio-serial-port {} is there twice", port.name));
            }
        }
        Ok(())
    }

    /// What the sandbox has to let the VMM remove at its end.
    pub fn socket_paths(&self) -> impl Iterator<Item = &Path> {
        self.ports.iter().map(|port| port.socket.as_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(words: &[&str]) -> Result<VirtioSerialConfig, String> {
        let mut words = words.iter().map(|word| (*word).to_owned());
        let mut config = VirtioSerialConfig::default();
        while let Some(flag) = words.next() {
            assert!(config.take_flag(&flag, &mut words)?, "{flag}");
        }
        config.validate().map(|()| config)
    }

    #[test]
    fn a_port_brings_its_controller_and_a_controller_needs_no_port() {
        assert!(!parsed(&[]).unwrap().enabled());
        assert!(!parsed(&["--virtio-serial", "0"]).unwrap().enabled());
        assert!(!VirtioSerialConfig::default().take_flag("--serial-sock", &mut std::iter::empty()).unwrap());
        if cfg!(target_os = "linux") {
            assert!(parsed(&["--virtio-serial", "1"]).unwrap().ports.is_empty());
            let config = parsed(&["--virtio-serial-port", "com.ruxn.x=/run/a=b.sock"]).unwrap();
            assert!(config.enabled());
            assert_eq!(config.ports[0].name, "com.ruxn.x");
            assert_eq!(config.socket_paths().collect::<Vec<_>>(), [Path::new("/run/a=b.sock")]);
        } else {
            assert!(parsed(&["--virtio-serial", "1"]).is_err());
        }
    }

    #[test]
    fn ports_no_guest_could_tell_apart_are_refused() {
        let long = format!("{}=/a", "x".repeat(LONGEST_NAME + 1));
        for wrong in ["=/a", "a", "a=", "a/b=/a", "a b=/a", "a\n=/a", long.as_str()] {
            assert!(parsed(&["--virtio-serial-port", wrong]).is_err(), "{wrong:?}");
        }
        let two = |a, b| parsed(&["--virtio-serial-port", a, "--virtio-serial-port", b]);
        assert!(two("a=/a", "a=/b").is_err());
        assert!(two("a=/a", "b=/a").is_err());
        assert!(parsed(&["--virtio-serial-port"]).is_err() && parsed(&["--virtio-serial", "yes"]).is_err());
        let ports = |count| VirtioSerialConfig {
            controller: false,
            ports: (0..count)
                .map(|at| SerialPortSpec { name: format!("p{at}"), socket: format!("/s{at}").into() })
                .collect(),
        };
        assert_eq!(ports(MOST_PORTS).validate().is_ok(), cfg!(target_os = "linux"));
        assert!(ports(MOST_PORTS + 1).validate().is_err());
    }
}
