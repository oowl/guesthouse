//! The boot picture of a VM on the native backend, where QEMU's display would be ([`super::dbus_frames`]).
//!
//! `guesthouse-vmm` has no D-Bus display. It shows the firmware's framebuffer on a socket that speaks as
//! the daemon's does: `boot-frames.sock` beside a daemon, which has `frames.sock` for the guest's own
//! desktop, and `frames.sock` itself on a machine with no daemon, where a virgl worker may show the
//! desktop too. Its buffers are plain memory, so a thread copies each picture out and gives the buffer
//! back at once, and the window draws it as it draws QEMU's.

use super::ring::{Buffers, read_pixels};
use super::socket_frames::build_formats;
use super::{CpuFrame, FrameRoute, FrameSource};
use guesthouse_frame_socket::{FrameSocket, Hello, Message, Packet, Release, SOCKET_NAME};
use rustix::net::{Shutdown, shutdown};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// Where the VMM is told what to do. Only a VM on the native backend has it in its run folder.
const CONTROL_SOCKET: &str = "vmm.sock";
/// The boot picture's, on a machine whose daemon has [`SOCKET_NAME`].
const BOOT_SOCKET: &str = "boot-frames.sock";
/// For the VMM to take what it's told, which it's only slow with if something is wrong.
const SEND_WAIT: Duration = Duration::from_secs(2);
/// No monitor's, only what the greeting has to say: the VMM looks at its framebuffer at its own pace.
const REFRESH_MILLIHERTZ: u32 = 60_000;

/// Where the VMM in this run folder shows what QEMU's display would, if it is a native one.
pub fn socket_in(run_folder: &Path, route: FrameRoute) -> Option<PathBuf> {
    if !run_folder.join(CONTROL_SOCKET).exists() {
        return None;
    }
    let beside_a_daemon = run_folder.join(BOOT_SOCKET);
    if beside_a_daemon.exists() {
        return Some(beside_a_daemon);
    }
    // On a machine with a daemon that one is the daemon's, which takes one viewer at a time: the window
    // itself, for the guest's own frames.
    let its_own = run_folder.join(SOCKET_NAME);
    (route != FrameRoute::FrameSocket && its_own.exists()).then_some(its_own)
}

pub struct VmmFrames {
    socket: Arc<FrameSocket>,
    newest: Arc<Mutex<Option<CpuFrame>>>,
    alive: Arc<AtomicBool>,
}

impl VmmFrames {
    /// Never waits for a VMM that takes no viewer now, as the window's own thread calls this. It's called
    /// again soon enough.
    pub fn connect(path: &Path, wake: Option<calloop::ping::Ping>) -> io::Result<Self> {
        let socket = Arc::new(FrameSocket::connect_now(path, SEND_WAIT)?);
        let hello = Hello {
            formats: build_formats(Vec::new(), true, false),
            refresh_millihertz: REFRESH_MILLIHERTZ,
            peak_nits: 0,
            wants_memory: true,
        };
        socket.send(&Message::Hello(hello), &[])?;
        let newest = Arc::new(Mutex::new(None));
        let alive = Arc::new(AtomicBool::new(true));
        let (from, to, going) = (socket.clone(), newest.clone(), alive.clone());
        thread::Builder::new().name("vmm-frames".into()).spawn(move || {
            let _ = read_all(&from, &to, wake.as_ref());
            going.store(false, Ordering::Relaxed);
        })?;
        Ok(Self { socket, newest, alive })
    }
}

/// Until the socket closes: the VM ended, another viewer came, or the window let go of it.
fn read_all(
    socket: &FrameSocket,
    newest: &Mutex<Option<CpuFrame>>,
    wake: Option<&calloop::ping::Ping>,
) -> io::Result<()> {
    let mut buffers = None;
    loop {
        let Some(Packet { message, fds }) = socket.receive()? else { continue };
        match message {
            Message::Ring(ring) => buffers = Buffers::new(&ring, fds),
            Message::Frame(frame) => {
                // Checked against the ring before anything is read: a guest may be behind these numbers.
                let picture = buffers.as_ref().and_then(|buffers: &Buffers| {
                    let file = buffers.slot(&frame)?;
                    Some(CpuFrame {
                        width: frame.descriptor.width,
                        height: frame.descriptor.height,
                        stride: frame.descriptor.stride,
                        bgra: read_pixels(&file, &frame.descriptor).ok()?,
                    })
                });
                socket.send(
                    &Message::Release(Release { generation: frame.generation, slot: frame.slot }),
                    &[],
                )?;
                if picture.is_some() {
                    *newest.lock().unwrap_or_else(PoisonError::into_inner) = picture;
                    if let Some(wake) = wake {
                        wake.ping();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Drop for VmmFrames {
    fn drop(&mut self) {
        // The thread holds the other reference and ends on the closed socket.
        let _ = shutdown(self.socket.as_ref(), Shutdown::Both);
    }
}

impl FrameSource for VmmFrames {
    fn newest_cpu(&mut self) -> Option<CpuFrame> {
        self.newest.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use guesthouse_frame_socket::{Colour, Descriptor, Format, Frame, FrameListener, Ring, sized_buffer};
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::time::Instant;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("vmm-frames-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn has(&self, name: &str) {
            fs::write(self.0.join(name), "").unwrap();
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_boot_picture_is_the_vmm_s_and_never_asked_of_the_daemon_or_of_a_qemu() {
        let folder = Folder::new("where");
        let own = |route| socket_in(&folder.0, route);
        folder.has("frames.sock");
        assert_eq!(own(FrameRoute::QemuDisplay), None, "a QEMU's folder");
        folder.has("vmm.sock");
        assert_eq!(own(FrameRoute::FrameSocket), None, "the daemon's socket");
        for route in [FrameRoute::QemuDisplay, FrameRoute::Forwarded] {
            assert_eq!(own(route), Some(folder.0.join("frames.sock")));
        }
        folder.has("boot-frames.sock");
        assert_eq!(own(FrameRoute::FrameSocket), Some(folder.0.join("boot-frames.sock")));
    }

    #[test]
    fn each_picture_is_copied_out_its_buffer_given_back_and_the_end_noticed() {
        let folder = Folder::new("read");
        let path = folder.0.join("boot-frames.sock");
        let listener = FrameListener::bind(&path).unwrap();
        let mut boot = VmmFrames::connect(&path, None).unwrap();
        let vmm = listener.accept().unwrap();
        let Message::Hello(hello) = vmm.receive().unwrap().unwrap().message else { panic!("no greeting") };
        assert!(hello.wants_memory);

        let mut slot = File::from(sized_buffer("slot", 32).unwrap());
        slot.write_all(&[7; 32]).unwrap();
        vmm.send(&Message::Ring(Ring { generation: 1, slots: 1, size: 32 }), &[slot.as_fd()]).unwrap();
        let format = Format { fourcc: u32::from_le_bytes(*b"XR24"), modifier: 0 };
        let good = Descriptor { width: 3, height: 2, stride: 16, offset: 0, format, colour: Colour::SRGB };
        // The first says more than the buffer holds, and only its buffer comes back.
        for (sequence, height) in [(1, 3), (2, 2)] {
            let descriptor = Descriptor { height, ..good };
            vmm.send(&Message::Frame(Frame { generation: 1, slot: 0, sequence, descriptor }), &[]).unwrap();
            let back = vmm.receive().unwrap().unwrap().message;
            assert_eq!(back, Message::Release(Release { generation: 1, slot: 0 }));
        }
        let end = Instant::now() + Duration::from_secs(5);
        let picture = loop {
            if let Some(picture) = boot.newest_cpu() {
                break picture;
            }
            assert!(Instant::now() < end, "no picture came");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!((picture.width, picture.height, picture.stride), (3, 2, 16));
        assert_eq!(picture.bgra, [7; 32]);
        assert!(boot.newest_cpu().is_none(), "each is drawn once");

        assert!(boot.alive());
        drop(vmm);
        while boot.alive() {
            assert!(Instant::now() < end, "the end was never noticed");
            thread::sleep(Duration::from_millis(1));
        }
    }
}
