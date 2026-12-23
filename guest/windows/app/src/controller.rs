//! Whether this Windows runs in one of Guesthouse's VMs. The same Windows may also start on a PC,
//! straight from its drive, and there nothing of ours may run. Every VM has a virtio-serial controller
//! and a PC has none, so the list of devices that are there now tells which it is. It has to be the
//! controller and not its port: the port comes only with the virtio driver, which the host sends
//! through the agent.
//!
//! Any account may ask Windows all of this.

use crate::agent::is_serial_controller;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_CLASS, CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT,
    CM_Get_DevNode_Status, CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW, CM_LOCATE_DEVNODE_NORMAL,
    CM_Locate_DevNodeW, CM_PROB_DISABLED, CR_BUFFER_SMALL, CR_SUCCESS, DN_HAS_PROBLEM,
};

/// Has [`present`] take its filter for a class of devices, by the class's GUID.
pub const CLASS: u32 = CM_GETIDLIST_FILTER_CLASS;

/// Whether the VM's serial controller is there and not disabled, or `None` when Windows gave no list. A
/// controller with any other problem counts: without a driver, too, this is a VM.
pub fn here() -> Option<bool> {
    let devices = pci_devices()?;
    let mut controllers = devices.iter().filter(|id| is_serial_controller(id)).filter_map(|id| node(id));
    Some(controllers.any(|controller| problem(controller) != Some(CM_PROB_DISABLED)))
}

/// The PCI devices that are there.
pub fn pci_devices() -> Option<Vec<String>> {
    present("PCI", CM_GETIDLIST_FILTER_ENUMERATOR)
}

/// The instance IDs of the devices that are there now, of those the filter takes. `None` is for an
/// error, which says nothing about what is there.
pub fn present(filter: &str, by: u32) -> Option<Vec<String>> {
    let filter = wide(filter);
    let flags = by | CM_GETIDLIST_FILTER_PRESENT;
    // A device may come between the two calls, and the list then no longer fits.
    for _ in 0..2 {
        let mut length = 0;
        // SAFETY: the filter ends in a NUL, and the length is written to a number of ours.
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut length, filter.as_ptr(), flags) } != CR_SUCCESS {
            return None;
        }
        let mut list = vec![0u16; length.max(1) as usize];
        // SAFETY: the list has room for as many units as it is said to.
        match unsafe { CM_Get_Device_ID_ListW(filter.as_ptr(), list.as_mut_ptr(), list.len() as u32, flags) }
        {
            CR_SUCCESS => return Some(texts(&list)),
            CR_BUFFER_SMALL => {}
            _ => return None,
        }
    }
    None
}

/// Windows' number for a device that is there, by its instance ID.
pub fn node(id: &str) -> Option<u32> {
    let id = wide(id);
    let mut node = 0;
    // SAFETY: the ID ends in a NUL, and the number is written to one of ours.
    let found = unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) };
    (found == CR_SUCCESS).then_some(node)
}

/// What is wrong with a device, as Windows' `CM_PROB_` number: 0 when nothing is, `None` when Windows
/// didn't say.
pub fn problem(node: u32) -> Option<u32> {
    let (mut status, mut number) = (0, 0);
    // SAFETY: both numbers written to are ours.
    let read = unsafe { CM_Get_DevNode_Status(&mut status, &mut number, node, 0) };
    (read == CR_SUCCESS).then_some(if status & DN_HAS_PROBLEM == 0 { 0 } else { number })
}

/// The texts of a list in which each ends in a NUL and an empty one ends them all.
fn texts(list: &[u16]) -> Vec<String> {
    list.split(|&unit| unit == 0).filter(|text| !text.is_empty()).map(String::from_utf16_lossy).collect()
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_ends_at_its_empty_text() {
        assert_eq!(texts(&wide("PCI\\A\0PCI\\B\0")), ["PCI\\A", "PCI\\B"]);
        assert!(texts(&[0]).is_empty() && texts(&[]).is_empty());
    }

    #[test]
    fn the_devices_that_are_there_have_a_node_and_a_state() {
        let devices = pci_devices().expect("a list of PCI devices");
        for id in &devices {
            assert!(id.to_ascii_uppercase().starts_with("PCI\\"), "{id}");
            // A device may go at any moment, so not each has to be there still.
            if let Some(node) = node(id) {
                assert!(problem(node).is_some(), "{id}");
            }
        }
        assert!(here().is_some());
        assert!(
            present("NoSuchEnumeratorOfOurs", CM_GETIDLIST_FILTER_ENUMERATOR).unwrap_or_default().is_empty()
        );
    }

    #[test]
    fn a_device_that_is_not_there_has_no_node() {
        assert_eq!(node(r"PCI\VEN_1AF4&DEV_1003&SUBSYS_00000000&REV_00\NOT_THERE"), None);
        assert_eq!(node("not an ID"), None);
    }
}
