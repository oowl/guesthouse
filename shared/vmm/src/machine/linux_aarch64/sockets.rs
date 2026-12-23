// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The sockets of the serial port and the frames.

use super::*;

// The regular PL011 and UVC socket servers combine bind and thread creation.
// Bind on the startup thread so the polling threads can inherit confinement.
#[derive(Default)]
pub(super) struct SerialTx(pub(super) Mutex<Option<Arc<UnixStream>>>);

pub(super) struct InteractiveUart(pub(super) Arc<Pl011>, pub(super) Arc<SerialTx>);

impl MmioDevice for InteractiveUart {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn read(&self, offset: u64, size: usize) -> u64 {
        self.0.read(offset, size)
    }
    fn write(&self, offset: u64, size: usize, value: u64) {
        self.0.write(offset, size, value);
        // Keep the console log authoritative. A full nonblocking client buffer
        // must never stall a vCPU in the UARTDR exit.
        if offset == 0
            && let Some(mut stream) = self.1.0.lock().unwrap().as_deref()
        {
            let _ = stream.write_all(&[value as u8]);
        }
    }
}

pub(super) struct RuntimePath {
    pub(super) path: PathBuf,
    pub(super) inode: u64,
}

impl Drop for RuntimePath {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|meta| meta.ino() == self.inode) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) enum StreamDevice {
    Serial(Arc<Pl011>, Arc<SerialTx>),
    Camera(Arc<XhciPci>),
}

pub struct BoundArmSocket {
    pub(super) listener: UnixListener,
    pub(super) device: StreamDevice,
    pub(super) _path: RuntimePath,
}

pub struct ArmPlatformWorker {
    pub(super) stop: Arc<crate::os::WakePipe>,
    pub(super) worker: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl Drop for ArmPlatformWorker {
    fn drop(&mut self) {
        self.stop.force_wake();
        if let Some(worker) = self.worker.take() {
            match worker.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => eprintln!("guesthouse-vmm: ARM64 platform worker: {err}"),
                Err(_) => eprintln!("guesthouse-vmm: ARM64 platform worker panicked"),
            }
        }
    }
}

impl BoundArmSocket {
    pub(super) fn bind(path: &Path, device: StreamDevice) -> io::Result<Self> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let (listener, inode) =
            crate::arch::x86_64::serial::bind_socket_0600(path, true, |stage| UnixListener::bind(stage))?;
        let guard = RuntimePath { path: path.to_owned(), inode };
        listener.set_nonblocking(true)?;
        Ok(Self { listener, device, _path: guard })
    }

    pub fn start(self) -> io::Result<ArmPlatformWorker> {
        let stop = Arc::new(crate::os::WakePipe::new()?);
        let poller = crate::os::EventPoller::new()?;
        poller.register(stop.read_raw(), 0, true, false)?;
        poller.register(self.listener.as_raw_fd(), 1, true, false)?;
        let name = match &self.device {
            StreamDevice::Serial(..) => "pl011",
            StreamDevice::Camera(_) => "xhci-camera",
        };
        let worker = std::thread::Builder::new().name(name.into()).spawn(move || self.serve(poller))?;
        Ok(ArmPlatformWorker { stop, worker: Some(worker) })
    }

    fn serve(self, poller: crate::os::EventPoller) -> io::Result<()> {
        let mut events = [crate::os::PollEvent::default(); 3];
        let mut client: Option<Arc<UnixStream>> = None;
        let mut buf = vec![
            0;
            match self.device {
                StreamDevice::Camera(_) => 640 * 480 * 2,
                StreamDevice::Serial(..) => 4096,
            }
        ];
        let mut used = 0;
        loop {
            let ready = match poller.wait(&mut events, None) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => other?,
            };
            for event in &events[..ready] {
                match event.token {
                    0 => return Ok(()),
                    1 => {
                        let stream = match self.listener.accept() {
                            Ok((stream, _)) => stream,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                                ) =>
                            {
                                continue;
                            }
                            Err(e) => return Err(e),
                        };
                        if client.is_some() || crate::os::verify_peer_euid(stream.as_raw_fd()).is_err() {
                            continue;
                        }
                        stream.set_nonblocking(true)?;
                        poller.register(stream.as_raw_fd(), 2, true, false)?;
                        let stream = Arc::new(stream);
                        match &self.device {
                            StreamDevice::Serial(_, tx) => *tx.0.lock().unwrap() = Some(stream.clone()),
                            StreamDevice::Camera(xhci) => xhci.set_port_connected(3, Some(3)),
                        }
                        client = Some(stream);
                        used = 0;
                    }
                    _ => {
                        let Some(mut stream) = client.as_deref() else { continue };
                        match stream.read(&mut buf[used..]) {
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                                ) =>
                            {
                                continue;
                            }
                            Err(_) | Ok(0) => {
                                poller.deregister(stream.as_raw_fd())?;
                                client = None;
                                self.disconnect();
                            }
                            Ok(n) => match &self.device {
                                StreamDevice::Serial(uart, _) => uart.inject_rx(&buf[..n]),
                                StreamDevice::Camera(xhci) => {
                                    used += n;
                                    if used == buf.len() {
                                        xhci.push_camera_frame(buf.clone());
                                        used = 0;
                                    }
                                }
                            },
                        }
                    }
                }
            }
        }
    }

    fn disconnect(&self) {
        match &self.device {
            StreamDevice::Serial(_, tx) => *tx.0.lock().unwrap() = None,
            StreamDevice::Camera(xhci) => {
                xhci.set_port_connected(3, None);
                xhci.clear_camera_stream();
            }
        }
    }
}

impl Drop for BoundArmSocket {
    fn drop(&mut self) {
        self.disconnect();
    }
}
