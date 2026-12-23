// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process USB host passthrough (`guesthouse-kosm-helper usb-helper`) isolating
//! macOS IOKit and Linux usbfs access outside the `guesthouse-vmm` sandbox.

use std::os::fd::RawFd;
use std::time::Duration;

pub mod client;
pub mod helper;
#[cfg(target_os = "macos")]
pub mod iokit;
pub mod proto;
#[cfg(target_os = "linux")]
pub mod usbfs;

#[cfg(test)]
mod event_tests;
#[cfg(test)]
mod tests;

pub use client::UsbHelperClient;
pub use helper::{BoundUsbHelper, UsbHelperConfig, UsbHelperServer, UsbHelperStop};
#[cfg(target_os = "macos")]
pub use iokit::IokitUsbBackend;
#[cfg(target_os = "linux")]
pub use usbfs::UsbFsBackend;

/// USB device speed reported by the helper backend, mapped to xHCI Table 7-13 values.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum UsbDeviceSpeed {
    Low = 2,
    Full = 1,
    High = 3,
    Super = 4,
}

impl UsbDeviceSpeed {
    pub fn from_wire(v: u8) -> Self {
        match v {
            1 => Self::Full,
            2 => Self::Low,
            4 => Self::Super,
            _ => Self::High,
        }
    }

    pub fn from_iokit(v: u8) -> Self {
        match v {
            0 => Self::Low,
            1 => Self::Full,
            3 | 4 => Self::Super,
            _ => Self::High,
        }
    }

    pub fn xhci_speed_id(self) -> u32 {
        u32::from(self as u8)
    }
}

/// Outcome of a forwarded USB EP0 control transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbControlReply {
    DataIn(Vec<u8>),
    Ack,
    Stall,
    /// The request is on its way. A [`UsbEvent::Done`] for endpoint 0 says how it ended.
    Pending,
    /// The device is not plugged in any more.
    Gone,
}

/// Outcome of a forwarded non-EP0 bulk/interrupt transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbTransferReply {
    Data(Vec<u8>),
    /// Nothing was sent or received. The same transfer can be asked again.
    Nak,
    Stall,
    /// The transfer stays open until a [`UsbEvent::Done`] says how it ended, or it is cancelled.
    Pending,
    /// The device is not plugged in any more.
    Gone,
}

/// What a backend that leaves transfers open has to tell later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbEvent {
    /// A transfer that was `Pending` has ended. A control request's is that of endpoint 0.
    Done { handle: u32, ep_addr: u8, reply: UsbTransferReply },
    /// The device is not plugged in any more. This is told until its handle is closed.
    Unplugged { handle: u32 },
    /// Nothing happened, or there are other requests to answer first.
    Idle,
}

/// Host USB operations shared by IOKit, usbfs and mock devices.
pub trait UsbHostBackend: Send + Sync {
    fn open(&self, device_id: &str, vendor_id: u16, product_id: u16)
    -> Result<(u32, UsbDeviceSpeed), String>;
    fn close(&self, handle: u32);
    fn reset(&self, handle: u32) -> Result<(), String>;
    fn control(&self, handle: u32, setup: [u8; 8], data_out: &[u8]) -> Result<UsbControlReply, String>;
    fn transfer(
        &self,
        handle: u32,
        ep_addr: u8,
        data_out: &[u8],
        max_in_len: usize,
    ) -> Result<UsbTransferReply, String>;

    // Only a backend that answers `Pending` has anything to do in these.

    /// Takes back what is `Pending` on an endpoint, so that no event tells of it. With `keep` the guest has
    /// only stopped, and may ask for the same read again: what it had got must not be lost.
    fn cancel(&self, _handle: u32, _ep_addr: u8, _keep: bool) {}

    fn next_event(&self) -> Option<UsbEvent> {
        None
    }

    /// Descriptors that become writable, or hang up, when there may be a next event.
    fn watched(&self) -> Vec<RawFd> {
        Vec::new()
    }

    /// When to ask for the next event though none of [`Self::watched`] has said a word, because something
    /// waits that they don't tell of.
    fn ask_again(&self) -> Option<Duration> {
        None
    }
}
