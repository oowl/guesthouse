// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Modern `virtio-serial-pci` (`1af4:1043`) with named ports, each served on a Unix socket of its own.
//!
//! It does for a guest what QEMU's `virtio-serial-pci` with `virtserialport`s on listening sockets does:
//! Linux' `virtio_console` makes `/dev/virtio-ports/<name>` of a port, and virtio-win's `vioser` makes
//! `\\.\Global\<name>`. A controller without a port is of use too: Guesthouse's service in Windows takes
//! it as the sign that Windows runs in the VM.
//!
//! One thread serves all ports. A vCPU only wakes it, and nothing of a port waits in memory of ours: what
//! the guest writes stays in its ring until the client reads, and what a client writes stays in its
//! socket until the guest does. With no client, the guest's words are taken and dropped, as with QEMU.

mod config;
mod control;
mod guest;
mod socket;
// Only a Linux host has the device. The poller of macOS says nothing of a client that hangs up unless it is
// watched for reading or writing, which the tests rely on.
#[cfg(all(test, target_os = "linux"))]
mod tests;
mod worker;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

pub use config::{SerialPortSpec, VirtioSerialConfig};
use guest::GuestSide;
use socket::PortSocket;
use worker::Worker;

use crate::os::WakePipe;
use crate::pci::bus::PciBdf;
use crate::virtio::VIRTIO_COMMON_FEATURES;
use crate::virtio::pci::{VirtioActivateContext, VirtioDevice};

const VIRTIO_ID_CONSOLE: u16 = 3;
/// Communication controller, "other", as QEMU's.
const PCI_CLASS_COMMUNICATION_OTHER: u32 = 0x07_80_00;
const VIRTIO_CONSOLE_F_MULTIPORT: u64 = 1 << 1;
/// Ring sizes, the same as QEMU's.
const DATA_QUEUE_SIZE: u16 = 128;
const CONTROL_QUEUE_SIZE: u16 = 32;
/// Queue numbers. Port 0, which only a console may have, comes before the control queues and every
/// other port after them.
const PORT0_TX: usize = 1;
const CONTROL_TO_GUEST: usize = 2;
const CONTROL_FROM_GUEST: usize = 3;
const FIRST_NAMED_PORT_QUEUE: usize = 4;
/// Offset of `max_nr_ports` in the device's configuration, behind the size of a console.
const CONFIG_MAX_PORTS: usize = 4;
const CONFIG_LEN: usize = 12;

struct Shared {
    wake: WakePipe,
    stopped: AtomicBool,
    /// The rings of a running driver. Whoever holds it may touch guest RAM, so once `reset` has emptied
    /// it nothing of the last guest is written any more.
    guest: Mutex<Option<GuestSide>>,
}

impl Shared {
    fn guest(&self) -> MutexGuard<'_, Option<GuestSide>> {
        self.guest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

enum Service {
    Bound(Vec<PortSocket>),
    Running(JoinHandle<()>),
    Ended,
}

pub struct VirtioSerialDevice {
    names: Vec<Arc<str>>,
    shared: Arc<Shared>,
    service: Mutex<Service>,
}

impl VirtioSerialDevice {
    /// Binds every port's socket. No thread runs before [`Self::start_worker`], so the sandbox can be
    /// entered in between.
    pub fn bind(config: &VirtioSerialConfig) -> Result<Self, String> {
        let bind = |port: &SerialPortSpec| {
            PortSocket::bind(&port.socket)
                .map_err(|e| format!("bind --virtio-serial-port {}: {e}", port.socket.display()))
        };
        let sockets = config.ports.iter().map(bind).collect::<Result<_, _>>()?;
        let shared = Shared {
            wake: WakePipe::new().map_err(|e| format!("virtio-serial: {e}"))?,
            stopped: AtomicBool::new(false),
            guest: Mutex::new(None),
        };
        Ok(Self {
            names: config.ports.iter().map(|port| port.name.as_str().into()).collect(),
            shared: Arc::new(shared),
            service: Mutex::new(Service::Bound(sockets)),
        })
    }

    pub fn start_worker(&self) -> io::Result<()> {
        let mut service = self.service.lock().unwrap_or_else(PoisonError::into_inner);
        let Service::Bound(sockets) = &mut *service else { return Ok(()) };
        let worker = Worker::new(Arc::clone(&self.shared), std::mem::take(sockets))?;
        let thread = thread::Builder::new().name("virtio-serial".into()).spawn(move || worker.run())?;
        *service = Service::Running(thread);
        Ok(())
    }

    /// Hangs up on every client and takes the sockets away.
    pub fn shutdown(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.wake.force_wake();
        let service = std::mem::replace(
            &mut *self.service.lock().unwrap_or_else(PoisonError::into_inner),
            Service::Ended,
        );
        if let Service::Running(thread) = service
            && thread.join().is_err()
        {
            eprintln!("guesthouse-vmm: the virtio-serial thread panicked");
        }
        *self.shared.guest() = None;
    }

    /// Port 0 counts, though there never is one here.
    fn max_ports(&self) -> usize {
        self.names.len() + 1
    }
}

impl Drop for VirtioSerialDevice {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Makes the device the configuration asks for, and has `add` put it at its place on the bus.
pub fn attach(
    config: &VirtioSerialConfig,
    bdf: Option<PciBdf>,
    add: impl FnOnce(PciBdf, Arc<dyn VirtioDevice>) -> Result<(), String>,
) -> Result<Option<Arc<VirtioSerialDevice>>, String> {
    let Some(bdf) = bdf else { return Ok(None) };
    let device = Arc::new(VirtioSerialDevice::bind(config)?);
    add(bdf, device.clone())?;
    Ok(Some(device))
}

impl VirtioDevice for VirtioSerialDevice {
    fn device_id(&self) -> u16 {
        VIRTIO_ID_CONSOLE
    }

    fn pci_class(&self) -> u32 {
        PCI_CLASS_COMMUNICATION_OTHER
    }

    fn device_features(&self) -> u64 {
        VIRTIO_COMMON_FEATURES | VIRTIO_CONSOLE_F_MULTIPORT
    }

    fn num_queues(&self) -> u16 {
        // Two for each port, and the two control queues.
        (2 * self.max_ports() + 2) as u16
    }

    fn queue_max_size(&self, q: u16) -> u16 {
        match usize::from(q) {
            CONTROL_TO_GUEST | CONTROL_FROM_GUEST => CONTROL_QUEUE_SIZE,
            _ => DATA_QUEUE_SIZE,
        }
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0u8; CONFIG_LEN];
        config[CONFIG_MAX_PORTS..CONFIG_MAX_PORTS + 4]
            .copy_from_slice(&(self.max_ports() as u32).to_le_bytes());
        for (at, byte) in data.iter_mut().enumerate() {
            let at = usize::try_from(offset).ok().and_then(|offset| offset.checked_add(at));
            *byte = at.and_then(|at| config.get(at)).copied().unwrap_or(0);
        }
    }

    fn activate(&self, ctx: VirtioActivateContext) {
        let multiport = ctx.features & VIRTIO_CONSOLE_F_MULTIPORT != 0;
        *self.shared.guest() = Some(GuestSide::new(ctx, multiport, &self.names));
        self.shared.wake.wake();
    }

    fn notify_queue(&self, _queue_idx: u16) {
        self.shared.wake.wake();
    }

    fn reset(&self) {
        *self.shared.guest() = None;
        // A client waits for the guest to open the port again, and its interest has to go.
        self.shared.wake.wake();
    }
}
