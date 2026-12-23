// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Which interface each endpoint of the device belongs to, by the device's own descriptors.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use super::urbs::Kind;

const TRANSFER_TYPE: u8 = 3;
const ISOCHRONOUS: u8 = 1;
const INTERRUPT: u8 = 3;

const CLASS_AUDIO: u8 = 0x01;
const CLASS_VIDEO: u8 = 0x0e;

/// The helper's request doesn't say how an endpoint is asked. Go by the device's descriptor, never by the
/// guest's endpoint context.
#[derive(Clone, Copy, Debug)]
pub(in crate::usb) struct Endpoint {
    pub(super) interface: u32,
    attributes: u8,
    max_packet: u16,
}

impl Endpoint {
    /// `None` for an isochronous one, which can't be passed on.
    pub(super) fn kind(self) -> Option<Kind> {
        match self.attributes & TRANSFER_TYPE {
            ISOCHRONOUS => None,
            INTERRUPT => Some(Kind::Interrupt),
            _ => Some(Kind::Bulk),
        }
    }

    /// The most bytes of one packet, or of all that a fast interrupt endpoint has at a time.
    pub(super) fn packet(self) -> usize {
        usize::from(self.max_packet & 0x7ff) * usize::from((self.max_packet >> 11 & 3) + 1)
    }
}

#[derive(Default)]
pub(in crate::usb) struct Endpoints {
    interfaces: BTreeSet<u32>,
    active_alt: HashMap<u32, u32>,
    by_alt: HashMap<(u32, u32), HashMap<u8, Endpoint>>,
    pub(super) active: HashMap<u8, Endpoint>,
}

impl Endpoints {
    pub(in crate::usb) fn get(&self, addr: u8) -> io::Result<Endpoint> {
        self.active.get(&addr).copied().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("USB endpoint {addr:#04x} missing from active configuration"),
            )
        })
    }

    pub(in crate::usb) fn interfaces(&self) -> Vec<u32> {
        self.interfaces.iter().copied().collect()
    }

    pub(in crate::usb) fn set_altsetting(&mut self, interface: u32, altsetting: u32) {
        self.active_alt.insert(interface, altsetting);
        self.rebuild_active();
    }

    fn rebuild_active(&mut self) {
        self.active.clear();
        for (&interface, &alt) in &self.active_alt {
            if let Some(table) = self.by_alt.get(&(interface, alt)) {
                for (&addr, &ep) in table {
                    self.active.insert(addr, ep);
                }
            }
        }
    }

    pub(in crate::usb) fn control_interface(&self, setup: [u8; 8]) -> io::Result<Option<u32>> {
        // The low byte of wIndex identifies the recipient. EP0 belongs to the device.
        let index = setup[4];
        match setup[0] & 0x1f {
            0x01 => Ok(Some(u32::from(index))),
            0x02 if !matches!(index, 0x00 | 0x80) => Ok(Some(self.get(index)?.interface)),
            _ => Ok(None),
        }
    }
}

pub(in crate::usb) fn parse_interfaces(mut descriptors: &[u8]) -> Vec<u32> {
    let mut interfaces = BTreeSet::new();
    while let [len, kind, ..] = descriptors {
        let len = usize::from(*len);
        if len < 2 || len > descriptors.len() {
            break;
        }
        let desc = &descriptors[..len];
        if *kind == 4 && len >= 9 {
            interfaces.insert(u32::from(desc[2]));
        }
        descriptors = &descriptors[len..];
    }
    interfaces.into_iter().collect()
}

pub(in crate::usb) fn parse_endpoints(mut descriptors: &[u8]) -> Endpoints {
    let mut endpoints = Endpoints::default();
    let mut ep_owner: HashMap<u8, u32> = HashMap::new();
    let mut current: Option<(u32, u32)> = None;
    while let [len, kind, ..] = descriptors {
        let len = usize::from(*len);
        if len < 2 || len > descriptors.len() {
            break;
        }
        let desc = &descriptors[..len];
        match kind {
            4 => {
                if len >= 9 {
                    let interface = u32::from(desc[2]);
                    let altsetting = u32::from(desc[3]);
                    endpoints.interfaces.insert(interface);
                    endpoints.active_alt.entry(interface).or_insert(0);
                    endpoints.by_alt.entry((interface, altsetting)).or_default();
                    current = Some((interface, altsetting));
                } else {
                    current = None;
                }
            }
            5 if len >= 7
                && let Some((interface, altsetting)) = current =>
            {
                let addr = desc[2];
                if let Some(&prev_iface) = ep_owner.get(&addr)
                    && prev_iface != interface
                {
                    // Ambiguous ownership must never cause us to disconnect an unrelated driver.
                    return Endpoints::default();
                }
                ep_owner.insert(addr, interface);
                let table = endpoints.by_alt.entry((interface, altsetting)).or_default();
                let max_packet = u16::from_le_bytes([desc[4], desc[5]]);
                table.entry(addr).or_insert(Endpoint { interface, attributes: desc[3], max_packet });
            }
            _ => {}
        }
        descriptors = &descriptors[len..];
    }
    endpoints.rebuild_active();
    endpoints
}

// usbfs exposes configuration descriptors consecutively after the device descriptor.
// Skip inactive configurations by wTotalLength. Read at most one u16-sized body.
pub(super) fn read_config_descriptors(
    file: &File,
    count: u8,
    active: Option<u8>,
) -> io::Result<Option<Vec<u8>>> {
    let mut offset = 18;
    for _ in 0..count {
        let mut header = [0; 9];
        file.read_exact_at(&mut header, offset)?;
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        if header[0] != 9 || header[1] != 2 || len < header.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if active == Some(header[5]) || (active.is_none() && count == 1) {
            let mut descriptors = vec![0; len - header.len()];
            file.read_exact_at(&mut descriptors, offset + header.len() as u64)?;
            return Ok(Some(descriptors));
        }
        offset += len as u64;
    }
    Ok(None)
}

pub(super) fn read_endpoints(file: &File, count: u8, active: Option<u8>) -> io::Result<Endpoints> {
    Ok(read_config_descriptors(file, count, active)?
        .map(|descriptors| parse_endpoints(&descriptors))
        .unwrap_or_default())
}

/// Whether the device is for sound or video that streams, by an interface of its own for that. An
/// isochronous endpoint alone isn't it: a Bluetooth adapter has one for calls, and works without.
pub(super) fn streams(mut descriptors: &[u8]) -> bool {
    let mut class = 0;
    while let [len, kind, ..] = descriptors {
        let len = usize::from(*len);
        if len < 2 || len > descriptors.len() {
            break;
        }
        let desc = &descriptors[..len];
        match kind {
            4 => class = desc.get(5).copied().unwrap_or(0),
            5 if matches!(class, CLASS_AUDIO | CLASS_VIDEO)
                && desc.get(3).is_some_and(|attributes| attributes & TRANSFER_TYPE == ISOCHRONOUS) =>
            {
                return true;
            }
            _ => {}
        }
        descriptors = &descriptors[len..];
    }
    false
}
