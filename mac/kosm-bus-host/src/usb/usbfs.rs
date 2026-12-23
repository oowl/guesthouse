// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Linux usbfs passthrough via `/dev/bus/usb` and `linux/usbdevice_fs.h`.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_int, c_void};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use super::proto::{MAX_USB_CONTROL_PAYLOAD_BYTES, MAX_USB_TRANSFER_PAYLOAD_BYTES};
use super::{UsbControlReply, UsbDeviceSpeed, UsbEvent, UsbHostBackend, UsbTransferReply};

mod descriptors;
mod urbs;
pub(super) use descriptors::parse_endpoints;
use descriptors::{Endpoints, parse_interfaces, read_config_descriptors, read_endpoints, streams};
use urbs::{Kind, MAX_KERNEL_BYTES, Urbs};

#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut c_void,
}

#[repr(C)]
struct SetInterface {
    interface: u32,
    altsetting: u32,
}

#[repr(C)]
struct DisconnectClaim {
    interface: u32,
    flags: u32,
    driver: [u8; 256],
}

#[repr(C)]
struct UsbdevfsIoctl {
    ifno: c_int,
    ioctl_code: c_int,
    data: *mut c_void,
}

// libc's const functions follow the target's _IOC layout, including the native pointer size.
const USB: u32 = b'U' as u32;
const USBDEVFS_CONTROL: libc::Ioctl = libc::_IOWR::<CtrlTransfer>(USB, 0);
const USBDEVFS_RESETEP: libc::Ioctl = libc::_IOR::<u32>(USB, 3);
const USBDEVFS_SETINTERFACE: libc::Ioctl = libc::_IOR::<SetInterface>(USB, 4);
const USBDEVFS_SETCONFIGURATION: libc::Ioctl = libc::_IOR::<u32>(USB, 5);
const USBDEVFS_CLAIMINTERFACE: libc::Ioctl = libc::_IOR::<u32>(USB, 15);
const USBDEVFS_RELEASEINTERFACE: libc::Ioctl = libc::_IOR::<u32>(USB, 16);
const USBDEVFS_IOCTL: libc::Ioctl = libc::_IOWR::<UsbdevfsIoctl>(USB, 18);
const USBDEVFS_RESET: libc::Ioctl = libc::_IO(USB, 20);
const USBDEVFS_CONNECT: libc::Ioctl = libc::_IO(USB, 23);
const USBDEVFS_DISCONNECT_CLAIM: libc::Ioctl = libc::_IOR::<DisconnectClaim>(USB, 27);
const USBDEVFS_GET_SPEED: libc::Ioctl = libc::_IO(USB, 31);
const USBDEVFS_DISCONNECT_CLAIM_EXCEPT_DRIVER: u32 = 2;

// Only for the few requests the kernel has to know about too. The others wait for as long as the guest.
const CONTROL_TIMEOUT_MS: u32 = 1_000;
/// This process's memory that a session may hold with transfers that wait. The kernel has its part of them
/// besides, up to [`MAX_KERNEL_BYTES`].
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
/// How often a transfer the kernel had no room for is tried again. Nothing tells when another program has
/// left some.
const ROOM_RETRY: Duration = Duration::from_millis(20);

const UNPLUGGED: &str = "it is not plugged in any more.";

fn is_gone(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENODEV | libc::ESHUTDOWN))
}

/// Only ever construct the path from two validated numbers. In particular, do not let
/// Path normalization hide repeated separators, trailing slashes or dot components.
fn parse_usbfs_device_path(id: &str) -> Result<PathBuf, String> {
    let invalid = || "invalid usbfs device ID (expected bus:dev or /dev/bus/usb/BBB/DDD)".to_owned();
    let (bus, dev) = if let Some(path) = id.strip_prefix("/dev/bus/usb/") {
        let (bus, dev) = path.split_once('/').ok_or_else(invalid)?;
        if bus.len() != 3 || dev.len() != 3 {
            return Err(invalid());
        }
        (bus, dev)
    } else {
        id.split_once(':').ok_or_else(invalid)?
    };
    let number = |s: &str| {
        if !(1..=3).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        s.parse::<u8>().map_err(|_| invalid())
    };
    let (bus, dev) = (number(bus)?, number(dev)?);
    if bus == 0 || !(1..=127).contains(&dev) {
        return Err(invalid());
    }
    Ok(PathBuf::from(format!("/dev/bus/usb/{bus:03}/{dev:03}")))
}

fn verify_descriptor(desc: &[u8; 18], vendor_id: u16, product_id: u16) -> Result<(), String> {
    if desc[..2] != [18, 1] {
        return Err("invalid USB device descriptor".to_owned());
    }
    let vid = u16::from_le_bytes([desc[8], desc[9]]);
    let pid = u16::from_le_bytes([desc[10], desc[11]]);
    if (vid, pid) != (vendor_id, product_id) {
        return Err(format!(
            "USB VID/PID mismatch: expected {vendor_id:04x}:{product_id:04x}, found {vid:04x}:{pid:04x}"
        ));
    }
    Ok(())
}

fn ioctl_result(rc: libc::c_int) -> io::Result<usize> {
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc as usize) }
}

fn device_speed(result: io::Result<usize>) -> io::Result<UsbDeviceSpeed> {
    match result {
        Ok(1) => Ok(UsbDeviceSpeed::Low),
        Ok(2) => Ok(UsbDeviceSpeed::Full),
        Ok(5 | 6) => Ok(UsbDeviceSpeed::Super),
        Ok(_) => Ok(UsbDeviceSpeed::High),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL)) => Ok(UsbDeviceSpeed::High),
        Err(e) => Err(e),
    }
}

fn detach_interfaces_with(
    interfaces: &[u32],
    detached: &mut HashSet<u32>,
    mut disconnect_claim: impl FnMut(u32) -> io::Result<()>,
    mut release_interface: impl FnMut(u32),
) -> io::Result<()> {
    for &interface in interfaces {
        match disconnect_claim(interface) {
            Ok(()) => {
                release_interface(interface);
                detached.insert(interface);
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

struct OpenUsbDevice {
    fd: File,
    config_count: u8,
    endpoints: Endpoints,
    claimed: Vec<u32>,
    detached: HashSet<u32>,
    // After `fd`: closing it is what ends the kernel's use of these.
    urbs: Urbs,
}

impl OpenUsbDevice {
    fn open(path: &Path, vendor_id: u16, product_id: u16) -> Result<(Self, UsbDeviceSpeed), String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| match e.raw_os_error() {
                Some(libc::ENOENT | libc::ENODEV) => UNPLUGGED.to_owned(),
                _ => format!("open {}: {e}", path.display()),
            })?;
        // SAFETY: all-zero stat is valid storage for fstat.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fstat fills stat from the opened descriptor, without resolving the path again.
        if unsafe { libc::fstat(file.as_raw_fd(), &mut stat) } < 0 {
            return Err(format!("fstat {}: {}", path.display(), io::Error::last_os_error()));
        }
        if stat.st_mode & libc::S_IFMT != libc::S_IFCHR {
            return Err(format!("{} is not a character device", path.display()));
        }
        // Verify identity on this fd before any ioctl can alter the device or detach its driver.
        let mut desc = [0; 18];
        file.read_exact_at(&mut desc, 0).map_err(|e| format!("read USB device descriptor: {e}"))?;
        verify_descriptor(&desc, vendor_id, product_id)?;

        // SAFETY: GET_SPEED takes no pointer and returns the speed directly.
        let result = ioctl_result(unsafe { libc::ioctl(file.as_raw_fd(), USBDEVFS_GET_SPEED, 0) });
        let speed = device_speed(result).map_err(|e| format!("USBDEVFS_GET_SPEED: {e}"))?;
        let mut device = Self {
            fd: file,
            config_count: desc[17],
            endpoints: Endpoints::default(),
            claimed: Vec::new(),
            detached: HashSet::new(),
            urbs: Urbs::default(),
        };
        let descriptors = device.active_descriptors().unwrap_or_default();
        if streams(&descriptors) {
            return Err("it streams sound or video, which this machine cannot be given yet.".to_owned());
        }
        device.endpoints = parse_endpoints(&descriptors);
        // All of it now, so that a device another program has is refused here, and not with the guest's
        // first transfer, where nobody would learn why.
        for interface in parse_interfaces(&descriptors) {
            match device.claim(interface) {
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                    return Err("another program or virtual machine on this PC is using it.".to_owned());
                }
                Err(e) if is_gone(&e) => return Err(UNPLUGGED.to_owned()),
                // The transfer that needs the interface tries once more, and fails with the reason.
                _ => {}
            }
        }
        Ok((device, speed))
    }

    fn active_configuration(&mut self) -> Option<u8> {
        let mut active = [0];
        (self.control([0x80, 0x08, 0, 0, 0, 0, 1, 0], &mut active).ok() == Some(1)).then_some(active[0])
    }

    fn active_descriptors(&mut self) -> Option<Vec<u8>> {
        let config = self.active_configuration();
        read_config_descriptors(&self.fd, self.config_count, config).ok().flatten()
    }

    fn claim_all(&mut self) {
        for interface in self.endpoints.interfaces() {
            // One that fails is tried again with the first transfer that needs it.
            let _ = self.claim(interface);
        }
    }

    fn claim(&mut self, interface: u32) -> io::Result<()> {
        if self.claimed.contains(&interface) {
            return Ok(());
        }
        let fd = self.fd.as_raw_fd();
        // SAFETY: CLAIMINTERFACE synchronously reads one u32.
        let result = ioctl_result(unsafe { libc::ioctl(fd, USBDEVFS_CLAIMINTERFACE, &interface) });
        match result {
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                // Detach a kernel driver atomically, but never steal another usbfs client's claim.
                let mut claim = DisconnectClaim {
                    interface,
                    flags: USBDEVFS_DISCONNECT_CLAIM_EXCEPT_DRIVER,
                    driver: [0; 256],
                };
                claim.driver[..5].copy_from_slice(b"usbfs");
                // SAFETY: claim has the usbdevfs_disconnect_claim layout and a terminated driver name.
                ioctl_result(unsafe { libc::ioctl(fd, USBDEVFS_DISCONNECT_CLAIM, &claim) })?;
                self.detached.insert(interface);
            }
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        self.claimed.push(interface);
        Ok(())
    }

    fn release_all(&mut self) {
        self.urbs.end_where(&self.fd, |_| true);
        for interface in self.claimed.drain(..) {
            // SAFETY: RELEASEINTERFACE reads one u32 while the owned fd is still open.
            unsafe { libc::ioctl(self.fd.as_raw_fd(), USBDEVFS_RELEASEINTERFACE, &interface) };
        }
    }

    fn set_configuration(&mut self, config: u32) -> io::Result<usize> {
        // Linux refuses SETCONFIGURATION while any interface is claimed (even by this fd)
        // or bound to a kernel driver. Release our own claims first, then detach non-usbfs
        // kernel drivers on every interface of the currently active configuration.
        self.release_all();
        let active_interfaces = match self.active_configuration() {
            Some(0) => Vec::new(),
            cfg => read_config_descriptors(&self.fd, self.config_count, cfg)
                .ok()
                .flatten()
                .map_or_else(|| self.endpoints.interfaces(), |desc| parse_interfaces(&desc)),
        };
        let fd = self.fd.as_raw_fd();
        detach_interfaces_with(
            &active_interfaces,
            &mut self.detached,
            |interface| {
                let mut claim = DisconnectClaim {
                    interface,
                    flags: USBDEVFS_DISCONNECT_CLAIM_EXCEPT_DRIVER,
                    driver: [0; 256],
                };
                claim.driver[..5].copy_from_slice(b"usbfs");
                // SAFETY: claim has the usbdevfs_disconnect_claim layout and a terminated driver name.
                ioctl_result(unsafe { libc::ioctl(fd, USBDEVFS_DISCONNECT_CLAIM, &claim) }).map(|_| ())
            },
            |interface| {
                // SAFETY: RELEASEINTERFACE reads one u32 while the owned fd is still open.
                unsafe { libc::ioctl(fd, USBDEVFS_RELEASEINTERFACE, &interface) };
            },
        )?;
        // SAFETY: SETCONFIGURATION reads one u32 configuration value.
        let result = ioctl_result(unsafe { libc::ioctl(fd, USBDEVFS_SETCONFIGURATION, &config) });
        if let Err(e) = result {
            // A host driver may have re-bound between release and SETCONFIGURATION.
            // Adopt it only if GET_CONFIGURATION confirms an exact match.
            let mut active = [0];
            if e.raw_os_error() != Some(libc::EBUSY)
                || config == 0
                || self.control([0x80, 0x08, 0, 0, 0, 0, 1, 0], &mut active)? != 1
                || u32::from(active[0]) != config
            {
                return Err(e);
            }
        }
        self.endpoints = read_endpoints(&self.fd, self.config_count, Some(config as u8)).unwrap_or_default();
        self.claim_all();
        Ok(0)
    }

    fn control(&mut self, setup: [u8; 8], buf: &mut [u8]) -> io::Result<usize> {
        let ctrl = CtrlTransfer {
            request_type: setup[0],
            request: setup[1],
            value: u16::from_le_bytes([setup[2], setup[3]]),
            index: u16::from_le_bytes([setup[4], setup[5]]),
            length: u16::try_from(buf.len()).map_err(|_| io::ErrorKind::InvalidInput)?,
            timeout: CONTROL_TIMEOUT_MS,
            data: buf.as_mut_ptr().cast(),
        };
        // These requests must update Linux's endpoint map as well as the device itself.
        let fd = self.fd.as_raw_fd();
        match (ctrl.request_type, ctrl.request) {
            (0x00, 0x09) => {
                if ctrl.length != 0 || ctrl.index != 0 || ctrl.value > 255 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                return self.set_configuration(u32::from(ctrl.value));
            }
            (0x01, 0x0b) => {
                if ctrl.length != 0 || ctrl.index > 255 || ctrl.value > 255 {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let setting =
                    SetInterface { interface: u32::from(ctrl.index), altsetting: u32::from(ctrl.value) };
                self.claim(setting.interface)?;
                let active = &self.endpoints.active;
                self.urbs.end_where(&self.fd, |ep| {
                    active.get(&ep).is_some_and(|endpoint| endpoint.interface == setting.interface)
                });
                // SAFETY: setting has the usbdevfs_setinterface layout and lives through the call.
                let rc = ioctl_result(unsafe { libc::ioctl(fd, USBDEVFS_SETINTERFACE, &setting) })?;
                self.endpoints.set_altsetting(setting.interface, setting.altsetting);
                return Ok(rc);
            }
            _ => {}
        }
        if let Some(interface) = self.endpoints.control_interface(setup)? {
            self.claim(interface)?;
        }
        // SAFETY: ctrl has the usbdevfs_ctrltransfer layout. The synchronous ioctl uses at
        // most wLength bytes in the live buffer, in the direction specified by bmRequestType.
        let n = ioctl_result(unsafe { libc::ioctl(fd, USBDEVFS_CONTROL, &ctrl) })?;
        // CLEAR_FEATURE(ENDPOINT_HALT) also resets the host-side data toggle.
        if (ctrl.request_type, ctrl.request, ctrl.value, ctrl.length) == (0x02, 0x01, 0, 0) {
            let ep = u32::from(setup[4]);
            // SAFETY: RESETEP reads one u32 endpoint address.
            ioctl_result(unsafe { libc::ioctl(fd, USBDEVFS_RESETEP, &ep) })?;
        }
        Ok(n)
    }

    /// Sends a control request on its way, unless the kernel has to take part in it.
    fn start_control(
        &mut self,
        setup: [u8; 8],
        data_out: &[u8],
        limit: usize,
    ) -> io::Result<UsbControlReply> {
        let length = usize::from(u16::from_le_bytes([setup[6], setup[7]]));
        if matches!((setup[0], setup[1]), (0x00, 0x09) | (0x01, 0x0b) | (0x02, 0x01)) {
            let mut data = data_out.to_vec();
            return control_reply(self.control(setup, &mut data), data.len());
        }
        if let Some(interface) = self.endpoints.control_interface(setup)? {
            self.claim(interface)?;
        }
        let mut buffer = setup.to_vec();
        buffer.extend_from_slice(data_out);
        buffer.resize(setup.len() + length, 0);
        // It goes to the kernel whole, so the length of its packets doesn't matter.
        self.urbs.start(&self.fd, 0, Kind::Control, 1, buffer, limit).map(|reply| match reply {
            // What the device had said when the guest stopped the same request.
            UsbTransferReply::Data(answer) => UsbControlReply::DataIn(answer),
            _ => UsbControlReply::Pending,
        })
    }

    fn start_transfer(&mut self, ep_addr: u8, buffer: Vec<u8>, limit: usize) -> io::Result<UsbTransferReply> {
        let endpoint = self.endpoints.get(ep_addr)?;
        let kind = endpoint.kind().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "isochronous transfers cannot be passed on")
        })?;
        self.claim(endpoint.interface)?;
        self.urbs.start(&self.fd, ep_addr, kind, endpoint.packet(), buffer, limit)
    }
}

impl Drop for OpenUsbDevice {
    fn drop(&mut self) {
        self.release_all();
        // Keep this set across SET_CONFIGURATION, which temporarily releases claims.
        // Reprobe only drivers we actually disconnected, after releasing all interfaces.
        for interface in self.detached.drain() {
            let request = UsbdevfsIoctl {
                ifno: interface as c_int,
                ioctl_code: USBDEVFS_CONNECT as c_int,
                data: std::ptr::null_mut(),
            };
            // SAFETY: request has the usbdevfs_ioctl layout. CONNECT takes no data pointer.
            unsafe { libc::ioctl(self.fd.as_raw_fd(), USBDEVFS_IOCTL, &request) };
        }
    }
}

/// Linux usbfs host USB backend for `guesthouse-kosm-helper usb-helper`.
#[derive(Default)]
pub struct UsbFsBackend {
    devices: Mutex<HashMap<u32, OpenUsbDevice>>,
    last_handle: AtomicU32,
    /// Whose transfer was told last, so that a busy device can't keep the others waiting.
    last_told: AtomicU32,
}

impl UsbFsBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn devices(&self) -> std::sync::MutexGuard<'_, HashMap<u32, OpenUsbDevice>> {
        self.devices.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn insert(&self, device: OpenUsbDevice) -> Result<u32, String> {
        let mut devices = self.devices();
        let previous = self
            .last_handle
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| "USB handle space exhausted".to_owned())?;
        let handle = previous + 1;
        devices.insert(handle, device);
        Ok(handle)
    }
}

impl UsbHostBackend for UsbFsBackend {
    fn open(
        &self,
        device_id: &str,
        vendor_id: u16,
        product_id: u16,
    ) -> Result<(u32, UsbDeviceSpeed), String> {
        let path = parse_usbfs_device_path(device_id)?;
        let (device, speed) = OpenUsbDevice::open(&path, vendor_id, product_id)?;
        Ok((self.insert(device)?, speed))
    }

    fn close(&self, handle: u32) {
        // Driver reprobe on drop can block. Release the handle table first.
        let device = self.devices().remove(&handle);
        drop(device);
    }

    fn reset(&self, handle: u32) -> Result<(), String> {
        let mut devices = self.devices();
        let device = devices.get_mut(&handle).ok_or("USB handle not open")?;
        // The kernel takes the interfaces of a device it resets from usbfs, and lets the host's drivers
        // have them. Released before and claimed after, none of them comes up in between.
        device.release_all();
        // SAFETY: RESET takes no argument and the lock keeps the fd alive.
        ioctl_result(unsafe { libc::ioctl(device.fd.as_raw_fd(), USBDEVFS_RESET, 0) })
            .map_err(|e| format!("USBDEVFS_RESET: {e}"))?;
        device.endpoints = parse_endpoints(&device.active_descriptors().unwrap_or_default());
        device.claim_all();
        Ok(())
    }

    fn control(&self, handle: u32, setup: [u8; 8], data_out: &[u8]) -> Result<UsbControlReply, String> {
        let is_in = setup[0] & 0x80 != 0;
        let length = usize::from(u16::from_le_bytes([setup[6], setup[7]]));
        let expected_out = if is_in { 0 } else { length };
        if length > MAX_USB_CONTROL_PAYLOAD_BYTES || data_out.len() != expected_out {
            return Err("USB control payload does not match wLength and direction".to_owned());
        }
        let mut devices = self.devices();
        // Its buffer starts with the setup packet.
        room_for(&devices, handle, 0, setup.len() + length)?;
        let limit = kernel_limit(&devices, handle);
        let device = devices.get_mut(&handle).ok_or("USB handle not open")?;
        match device.start_control(setup, data_out, limit) {
            Err(e) if is_gone(&e) => Ok(UsbControlReply::Gone),
            result => result.map_err(|e| format!("USB control transfer: {e}")),
        }
    }

    fn transfer(
        &self,
        handle: u32,
        ep_addr: u8,
        data_out: &[u8],
        max_in_len: usize,
    ) -> Result<UsbTransferReply, String> {
        let is_in = ep_addr & 0x80 != 0;
        if ep_addr & 0x70 != 0 || ep_addr & 0x0f == 0 {
            return Err("invalid USB endpoint address".to_owned());
        }
        if data_out.len() > MAX_USB_TRANSFER_PAYLOAD_BYTES || (is_in && !data_out.is_empty()) {
            return Err("invalid USB endpoint payload".to_owned());
        }
        let buffer = if is_in {
            // Room in the frame for the endpoint it is told with.
            vec![0; max_in_len.min(MAX_USB_TRANSFER_PAYLOAD_BYTES)]
        } else {
            data_out.to_vec()
        };
        let mut devices = self.devices();
        room_for(&devices, handle, ep_addr, buffer.len())?;
        let limit = kernel_limit(&devices, handle);
        let device = devices.get_mut(&handle).ok_or("USB handle not open")?;
        match device.start_transfer(ep_addr, buffer, limit) {
            Err(e) if is_gone(&e) => Ok(UsbTransferReply::Gone),
            result => result.map_err(|e| format!("USB endpoint transfer: {e}")),
        }
    }

    fn cancel(&self, handle: u32, ep_addr: u8, keep: bool) {
        if let Some(device) = self.devices().get_mut(&handle) {
            device.urbs.cancel(&device.fd, ep_addr, keep);
        }
    }

    fn next_event(&self) -> Option<UsbEvent> {
        let mut devices = self.devices();
        let last = self.last_told.load(Ordering::Relaxed);
        let mut order: Vec<u32> = devices.keys().copied().collect();
        order.sort_unstable_by_key(|handle| (*handle <= last, *handle));
        for handle in order {
            let limit = kernel_limit(&devices, handle);
            let Some(device) = devices.get_mut(&handle) else { continue };
            let event = if let Some((ep_addr, reply)) = device.urbs.next(&device.fd, limit) {
                UsbEvent::Done { handle, ep_addr, reply }
            } else if device.urbs.unplugged() {
                // Told until the VMM closes the device, which it may not know yet.
                UsbEvent::Unplugged { handle }
            } else {
                continue;
            };
            self.last_told.store(handle, Ordering::Relaxed);
            return Some(event);
        }
        None
    }

    fn watched(&self) -> Vec<RawFd> {
        // Writable is usbfs's word for a transfer to reap. One whose device is gone hangs up.
        self.devices().values().map(|device| device.fd.as_raw_fd()).collect()
    }

    fn ask_again(&self) -> Option<Duration> {
        self.devices().values().any(|device| device.urbs.waits_for_room()).then_some(ROOM_RETRY)
    }
}

/// How much the kernel may hold for this device, with what it holds for the others.
fn kernel_limit(devices: &HashMap<u32, OpenUsbDevice>, handle: u32) -> usize {
    let others = devices.iter().filter(|(h, _)| **h != handle).map(|(_, device)| device.urbs.in_kernel());
    MAX_KERNEL_BYTES.saturating_sub(others.sum())
}

/// Whether the guest may have a transfer of this length waiting too.
fn room_for(
    devices: &HashMap<u32, OpenUsbDevice>,
    handle: u32,
    ep_addr: u8,
    length: usize,
) -> Result<(), String> {
    let own = devices.get(&handle).map_or(length, |device| device.urbs.bytes_with(ep_addr, length));
    let others = devices.iter().filter(|(h, _)| **h != handle).map(|(_, device)| device.urbs.bytes());
    if own + others.sum::<usize>() > MAX_PENDING_BYTES {
        return Err("too much data waits for USB devices".to_owned());
    }
    Ok(())
}

/// Of a request that was made at once, and without data to the guest.
fn control_reply(result: io::Result<usize>, sent: usize) -> io::Result<UsbControlReply> {
    match result {
        Ok(n) if n == sent => Ok(UsbControlReply::Ack),
        Ok(_) => Err(io::Error::other("short USB control OUT transfer")),
        Err(e) if e.raw_os_error() == Some(libc::EPIPE) => Ok(UsbControlReply::Stall),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests;
