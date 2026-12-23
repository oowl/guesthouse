// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Gives a device of the PC to the guest and takes it back, on a root hub port of its own.

use super::XhciPci;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::{PortState, SlotState, XhciCore, XhciState, passthrough::*, regs::*};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::Arc;

impl XhciPci {
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn usb_list(&self) -> Vec<String> {
        Vec::new()
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn detach_passthrough(&self, _device_id: &str) -> Result<(), String> {
        Err("USB passthrough is unavailable on this host".into())
    }

    /// Return the IDs of all host USB passthrough devices currently attached.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn usb_list(&self) -> Vec<String> {
        let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        st.passthrough.iter().flatten().map(|d| d.info.device_id.clone()).collect()
    }

    /// Attach a host USB device opened via `client` onto an available USB 2.0 or USB 3.0 port.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn attach_passthrough(
        &self,
        client: &Arc<kosm_bus_host::UsbHelperClient>,
        device_id: &str,
        vendor_id: u16,
        product_id: u16,
    ) -> Result<u8, String> {
        {
            let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.passthrough.iter().flatten().any(|d| d.info.device_id == device_id) {
                return Err(format!("USB device {device_id} is already attached."));
            }
        }
        let (handle, speed) = client.open(device_id, vendor_id, product_id)?;
        let xhci_speed = speed.xhci_speed_id();
        let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        // Recheck identity after open, which ran without the controller lock.
        if st.passthrough.iter().flatten().any(|d| d.info.device_id == device_id) {
            drop(st);
            client.close(handle);
            return Err(format!("USB device {device_id} is already attached."));
        }
        // By the ports this controller has, of the speed the device needs.
        let superspeed = xhci_speed == SPEED_SUPER;
        let usable =
            |&(_, (port_id, usb3)): &(usize, (usize, bool))| usb3 == superspeed && port_id <= st.port_count();
        let ports: Vec<(usize, (usize, bool))> =
            PASSTHROUGH_PORTS.into_iter().enumerate().filter(usable).collect();
        let Some(&(pi, (port_id, _))) = ports.iter().find(|(i, _)| st.passthrough[*i].is_none()) else {
            drop(st);
            client.close(handle);
            return Err(format!(
                "all {} USB {} ports for devices of this PC are in use. Detach another one first.",
                ports.len(),
                if superspeed { 3 } else { 2 }
            ));
        };
        if let Err(e) = st.worker.start(&self.core) {
            drop(st);
            client.close(handle);
            return Err(format!("start USB passthrough worker: {e}"));
        }
        let info = AttachedUsbInfo {
            device_id: device_id.to_owned(),
            vendor_id,
            product_id,
            port_id: port_id as u8,
        };
        st.passthrough[pi] = Some(Arc::new(UsbPassthroughDevice::new(Arc::clone(client), handle, info)));
        st.ports[port_id - 1] = PortState::connected(xhci_speed);
        self.core.port_changed(&mut st, port_id as u8);
        if HELPER_TELLS {
            // With the first device there is something to wait for.
            st.worker.wake();
        }
        Ok(port_id as u8)
    }

    /// Detach a previously attached host USB passthrough device and emit a disconnect PSC event.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn detach_passthrough(&self, device_id: &str) -> Result<(), String> {
        let removed = {
            let mut st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pi) = st
                .passthrough
                .iter()
                .position(|dev| dev.as_ref().is_some_and(|d| d.info.device_id == device_id))
            else {
                return Err(format!("USB device {device_id} is not attached."));
            };
            self.core.take_device(&mut st, pi)
        };
        // Idle handles can close synchronously. A busy client closes on the worker.
        drop(removed);
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl XhciCore {
    /// Takes a device off its port and tells the guest. What is returned still has to be closed, without the
    /// state lock.
    pub(super) fn take_device(&self, st: &mut XhciState, at: usize) -> Option<Arc<UsbPassthroughDevice>> {
        let dev = st.passthrough[at].take()?;
        let port_id = dev.info.port_id;
        // Invalidate every binding before the port can be reused. A later
        // Enable Slot + Address Device must install entirely new contexts.
        for idx in 0..MAX_SLOTS {
            if st.slots[idx].port_id == port_id {
                st.cancel_slot(idx);
                if HELPER_TELLS {
                    // The slot stays the guest's until it disables it. A device that is plugged in again
                    // could get its number before, and the guest would then take the new one down.
                    st.slots[idx].port_id = 0;
                } else {
                    st.slots[idx] = SlotState::default();
                }
            }
        }
        let removed = st.worker.detach(dev);
        st.ports[usize::from(port_id) - 1] = PortState {
            portsc: PORTSC_PP | PORTSC_CSC | PORTSC_PLS_RXDETECT,
            portpmsc: 0,
            portli: 0,
            connected_speed: None,
        };
        self.port_changed(st, port_id);
        removed
    }
}
