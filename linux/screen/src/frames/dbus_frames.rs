//! QEMU's peer-to-peer D-Bus display listener using pure-Rust `zbus` (zero GTK/GIO).

use super::display_surface::{PIXMAN_A8R8G8B8, PIXMAN_X8R8G8B8, Surface};
use super::guest_cursor::CursorPicture;
use super::{CpuFrame, CursorUpdate, FrameSource, SlotFrame};
use guesthouse_app_core::monitor::LONGEST_LINE;
use guesthouse_app_core::own_socket::{self, Full};
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_frame_socket::{Colour, Descriptor, Format};
use rustix::net::{
    self, AddressFamily, SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags, SocketType,
};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, ErrorKind, IoSlice};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use zbus::interface;
use zbus::zvariant::OwnedFd as ZbusFd;

const ANSWER_TIME: Duration = Duration::from_secs(5);
const DISPLAY_INTERFACE: &str = "org.qemu.Display1";
const CONSOLE: &str = "/org/qemu/Display1/Console_0";
const LISTENER_PATH: &str = "/org/qemu/Display1/Listener";
const LISTENER_MAP: &str = "org.qemu.Display1.Listener.Unix.Map";
const LISTENER_DMABUF2: &str = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2";
const MOST_CURSOR_SIDE: i32 = 1024;
// High bit keeps QEMU dmabuf generations disjoint from SocketFrames / ForwardedFrames (which start at 1).
const DMABUF_GENERATION_BIT: u32 = 1 << 31;
static NEXT_DMABUF_GENERATION: AtomicU32 = AtomicU32::new(0);

fn next_dmabuf_generation() -> u32 {
    DMABUF_GENERATION_BIT | (NEXT_DMABUF_GENERATION.fetch_add(1, Ordering::Relaxed) & !DMABUF_GENERATION_BIT)
}

struct DmabufScanout {
    file: Arc<OwnedFd>,
    descriptor: Descriptor,
    generation: u32,
}

#[derive(Default)]
struct Shared {
    surface: Option<Surface>,
    dirty: bool,
    dmabuf: Option<DmabufScanout>,
    dmabuf_dirty: bool,
    dmabuf_unsupported: Option<(u32, u32, String)>,
    dmabuf_retry: bool,
    fallback_size: Option<(u32, u32)>,
    seen_fallback_size: bool,
    cursor: Option<CursorPicture>,
    cursor_on: Option<bool>,
    cursor_changed: bool,
}

impl Shared {
    /// Arms a dmabuf retry once the display mode changes away from the failed scanout size.
    /// Waits until `fallback_size` is seen first so QEMU's initial 2D console `ScanoutMap`
    /// on listener registration (before GL readback starts) does not bounce back into dmabuf.
    fn note_cpu_scanout(&mut self, width: u32, height: u32) {
        let Some(fallback) = self.fallback_size else {
            return;
        };
        if (width, height) == fallback {
            self.seen_fallback_size = true;
        } else if self.seen_fallback_size {
            self.dmabuf_retry = true;
        }
    }
}

struct Listener {
    shared: Arc<Mutex<Shared>>,
    wake: Option<calloop::ping::Ping>,
    allow_dmabuf: bool,
}

impl Listener {
    fn notify(&self) {
        if let Some(ping) = &self.wake {
            ping.ping();
        }
    }
}

#[interface(name = "org.qemu.Display1.Listener")]
impl Listener {
    #[zbus(property)]
    fn interfaces(&self) -> Vec<String> {
        if self.allow_dmabuf {
            vec![LISTENER_MAP.to_owned(), LISTENER_DMABUF2.to_owned()]
        } else {
            vec![LISTENER_MAP.to_owned()]
        }
    }

    // The pictures are taken as `&[u8]`, straight from the message: zbus fills a `Vec<u8>` one byte at
    // a time (serde's sequence path), about 55 ms for one 1920x1080 picture, which held a window drag
    // in QEMU's picture to 15 to 20 frames a second (issue 958).
    fn scanout(&self, width: u32, height: u32, stride: u32, pixman_format: u32, data: &[u8]) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.dmabuf = None;
            shared.dmabuf_dirty = false;
            shared.note_cpu_scanout(width, height);
            shared.surface = Surface::new(width, height, stride, pixman_format, data.to_vec());
            shared.dirty = true;
        }
        self.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn update(&self, x: i32, y: i32, w: i32, h: i32, stride: u32, _flags: u32, data: &[u8]) {
        if let Ok(mut shared) = self.shared.lock()
            && let Some(surface) = shared.surface.as_mut()
        {
            surface.write(x, y, w, h, stride, data);
            shared.dirty = true;
        }
        self.notify();
    }

    #[zbus(name = "UpdateDMABUF")]
    fn update_dmabuf(&self, _x: i32, _y: i32, _width: i32, _height: i32) {
        let mut wake = false;
        if let Ok(mut shared) = self.shared.lock()
            && shared.dmabuf.is_some()
        {
            shared.dmabuf_dirty = true;
            wake = true;
        }
        if wake {
            self.notify();
        }
    }

    fn disable(&self) {}

    fn mouse_set(&self, _x: i32, _y: i32, on: i32) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.cursor_on = Some(on != 0);
            shared.cursor_changed = true;
        }
        self.notify();
    }

    fn cursor_define(&self, width: i32, height: i32, hot_x: i32, hot_y: i32, data: Vec<u8>) {
        let sides = 1..=MOST_CURSOR_SIDE;
        if !sides.contains(&width)
            || !sides.contains(&height)
            || data.len() < width as usize * height as usize * 4
        {
            return;
        }
        if let Ok(mut shared) = self.shared.lock() {
            shared.cursor = Some(CursorPicture {
                width: width as u32,
                height: height as u32,
                pitch: width as u32 * 4,
                hot_x,
                hot_y,
                pixels: data,
            });
            shared.cursor_changed = true;
        }
        self.notify();
    }
}

struct MapListener {
    shared: Arc<Mutex<Shared>>,
    wake: Option<calloop::ping::Ping>,
}

#[interface(name = "org.qemu.Display1.Listener.Unix.Map")]
impl MapListener {
    fn scanout_map(
        &self,
        handle: ZbusFd,
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
    ) {
        let file: OwnedFd = handle.into();
        if let Ok(mut shared) = self.shared.lock() {
            shared.dmabuf = None;
            shared.dmabuf_dirty = false;
            shared.note_cpu_scanout(width, height);
            shared.surface = Surface::shared(width, height, stride, pixman_format, file, offset.into());
            shared.dirty = true;
        }
        if let Some(ping) = &self.wake {
            ping.ping();
        }
    }

    fn update_map(&self, _x: i32, _y: i32, _w: i32, _h: i32) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.dirty = true;
        }
        if let Some(ping) = &self.wake {
            ping.ping();
        }
    }
}

struct Dmabuf2Listener {
    shared: Arc<Mutex<Shared>>,
    wake: Option<calloop::ping::Ping>,
}

#[interface(name = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2")]
impl Dmabuf2Listener {
    #[zbus(name = "ScanoutDMABUF2")]
    #[allow(clippy::too_many_arguments)]
    fn scanout_dmabuf2(
        &self,
        fd: Vec<ZbusFd>,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        offset: Vec<u32>,
        stride: Vec<u32>,
        num_planes: u32,
        fourcc: u32,
        backing_width: u32,
        backing_height: u32,
        modifier: u64,
        y0_top: bool,
    ) {
        let (Some(first_fd), Some(&off), Some(&strd)) =
            (fd.into_iter().next(), offset.first(), stride.first())
        else {
            if let Ok(mut shared) = self.shared.lock() {
                shared.dmabuf = None;
                shared.dmabuf_dirty = false;
            }
            return;
        };
        let max_dim = i32::MAX as u32;
        if width == 0 || height == 0 || strd == 0 || width > max_dim || height > max_dim || strd > max_dim {
            if let Ok(mut shared) = self.shared.lock() {
                shared.dmabuf = None;
                shared.dmabuf_dirty = false;
            }
            return;
        }
        if num_planes != 1 || y0_top || x != 0 || y != 0 || backing_width != width || backing_height != height
        {
            let reason = format!(
                "num_planes={num_planes} y0_top={y0_top} rect=({x},{y},{width},{height}) backing=({backing_width},{backing_height})"
            );
            if let Ok(mut shared) = self.shared.lock() {
                shared.dmabuf = None;
                shared.dmabuf_dirty = false;
                shared.dmabuf_unsupported = Some((width, height, reason));
            }
            if let Some(ping) = &self.wake {
                ping.ping();
            }
            return;
        }
        let file: Arc<OwnedFd> = Arc::new(first_fd.into());
        let descriptor = Descriptor {
            width,
            height,
            stride: strd,
            offset: u64::from(off),
            format: Format { fourcc, modifier },
            colour: Colour::SRGB,
        };
        let generation = next_dmabuf_generation();
        if let Ok(mut shared) = self.shared.lock() {
            shared.dmabuf = Some(DmabufScanout { file, descriptor, generation });
            shared.dmabuf_dirty = true;
            shared.surface = None;
            shared.dirty = false;
        }
        if let Some(ping) = &self.wake {
            ping.ping();
        }
    }
}

fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    Ok(net::socketpair(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)?)
}

fn write_with_fd(stream: &UnixStream, command: &Value, fd: Option<&OwnedFd>) -> io::Result<()> {
    let text = format!("{}\n", guesthouse_basics::json_text::compact(command));
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let rights = fd.map(|fd| [fd.as_fd()]);
    if let Some(rights) = &rights {
        control.push(SendAncillaryMessage::ScmRights(rights));
    }
    net::sendmsg(stream, &[IoSlice::new(text.as_bytes())], &mut control, SendFlags::NOSIGNAL)?;
    Ok(())
}

fn ask(
    stream: &UnixStream,
    reader: &mut impl BufRead,
    command: Value,
    fd: Option<&OwnedFd>,
) -> io::Result<()> {
    write_with_fd(stream, &command, fd)?;
    loop {
        let Some(line) = read_capped_line(reader, LONGEST_LINE)? else {
            return Err(ErrorKind::UnexpectedEof.into());
        };
        let answer: Value = serde_json::from_str(&line).map_err(io::Error::other)?;
        if answer.get("return").is_some() {
            return Ok(());
        }
        if let Some(error) = answer.get("error") {
            return Err(io::Error::other(error["desc"].to_string()));
        }
    }
}

fn attach_and_run(
    monitor: &Path,
    shared: Arc<Mutex<Shared>>,
    alive: Arc<AtomicBool>,
    wake: Option<calloop::ping::Ping>,
    allow_dmabuf: bool,
) -> io::Result<()> {
    let (stream, _) = own_socket::connect(monitor, Full::Wait)?;
    stream.set_read_timeout(Some(ANSWER_TIME))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    read_capped_line(&mut reader, LONGEST_LINE)?;
    let (ours, theirs) = pair()?;
    let (listener_ours, listener_theirs) = pair()?;
    ask(&stream, &mut reader, json!({"execute": "qmp_capabilities"}), None)?;
    ask(
        &stream,
        &mut reader,
        json!({"execute": "getfd", "arguments": {"fdname": "display"}}),
        Some(&theirs),
    )?;
    ask(
        &stream,
        &mut reader,
        json!({"execute": "add_client", "arguments": {"protocol": "@dbus-display", "fdname": "display"}}),
        None,
    )?;

    let control_stream = UnixStream::from(ours);
    let control = zbus::blocking::connection::Builder::async_io_unix_stream(control_stream)
        .p2p()
        .build()
        .map_err(io::Error::other)?;
    let zfd = ZbusFd::from(listener_theirs);
    let iface = format!("{DISPLAY_INTERFACE}.Console");
    control
        .call_method(Option::<&str>::None, CONSOLE, Some(iface.as_str()), "RegisterListener", &(zfd,))
        .map_err(io::Error::other)?;

    let listener_stream = UnixStream::from(listener_ours);
    let mut builder = zbus::blocking::connection::Builder::async_io_unix_stream(listener_stream)
        .p2p()
        .serve_at(LISTENER_PATH, Listener { shared: shared.clone(), wake: wake.clone(), allow_dmabuf })
        .map_err(io::Error::other)?
        .serve_at(LISTENER_PATH, MapListener { shared: shared.clone(), wake: wake.clone() })
        .map_err(io::Error::other)?;
    if allow_dmabuf {
        builder =
            builder.serve_at(LISTENER_PATH, Dmabuf2Listener { shared, wake }).map_err(io::Error::other)?;
    }
    let _listener_conn = builder.build().map_err(io::Error::other)?;
    drop(control);
    while alive.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

pub struct DbusFrames {
    shared: Arc<Mutex<Shared>>,
    alive: Arc<AtomicBool>,
    allow_dmabuf: bool,
}

impl DbusFrames {
    pub fn connect(
        monitor: PathBuf,
        wake: Option<calloop::ping::Ping>,
        allow_dmabuf: bool,
        fallback_size: Option<(u32, u32)>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared { fallback_size, ..Shared::default() }));
        let alive = Arc::new(AtomicBool::new(true));
        let (s, a) = (shared.clone(), alive.clone());
        thread::spawn(move || {
            let _ = attach_and_run(&monitor, s, a.clone(), wake, allow_dmabuf);
            a.store(false, Ordering::Relaxed);
        });
        Self { shared, alive, allow_dmabuf }
    }

    pub fn allows_dmabuf(&self) -> bool {
        self.allow_dmabuf
    }

    pub fn dmabuf_unsupported(&self) -> Option<(u32, u32, String)> {
        self.shared.lock().ok().and_then(|s| s.dmabuf_unsupported.clone())
    }

    pub fn dmabuf_retry(&self) -> bool {
        self.shared.lock().is_ok_and(|s| s.dmabuf_retry)
    }
}

impl Drop for DbusFrames {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
}

impl FrameSource for DbusFrames {
    fn newest_slot(&mut self) -> Option<SlotFrame> {
        let mut shared = self.shared.lock().ok()?;
        if !std::mem::take(&mut shared.dmabuf_dirty) {
            return None;
        }
        let dmabuf = shared.dmabuf.as_ref()?;
        Some(SlotFrame::new(
            Arc::clone(&dmabuf.file),
            dmabuf.descriptor,
            dmabuf.generation,
            0,
            None,
            Box::new(|| {}),
        ))
    }

    fn newest_cpu(&mut self) -> Option<CpuFrame> {
        let mut shared = self.shared.lock().ok()?;
        if !std::mem::take(&mut shared.dirty) {
            return None;
        }
        let surface = shared.surface.as_mut()?;
        surface.refresh();
        if !matches!(surface.format, PIXMAN_X8R8G8B8 | PIXMAN_A8R8G8B8) {
            return None;
        }
        Some(CpuFrame {
            width: surface.width,
            height: surface.height,
            stride: surface.stride,
            bgra: surface.pixels.clone(),
        })
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        let mut shared = self.shared.lock().ok()?;
        if !std::mem::take(&mut shared.cursor_changed) {
            return None;
        }
        match (shared.cursor_on, &shared.cursor) {
            (Some(false), _) => Some(CursorUpdate::Hidden),
            (_, Some(cursor)) => Some(CursorUpdate::Picture(cursor.clone())),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// QEMU's side of the listener's socket: a zbus peer that calls the listener's methods.
    fn listener_and_qemu(
        allow_dmabuf: bool,
        fallback_size: Option<(u32, u32)>,
    ) -> (Arc<Mutex<Shared>>, zbus::blocking::Connection, zbus::blocking::Connection) {
        let (ours, qemu) = UnixStream::pair().unwrap();
        let shared = Arc::new(Mutex::new(Shared { fallback_size, ..Shared::default() }));
        let listener = Listener { shared: shared.clone(), wake: None, allow_dmabuf };
        let map = MapListener { shared: shared.clone(), wake: None };
        let dmabuf2 = Dmabuf2Listener { shared: shared.clone(), wake: None };
        let guid = zbus::Guid::generate();
        let served = thread::spawn(move || {
            let mut builder = zbus::blocking::connection::Builder::async_io_unix_stream(ours)
                .server(guid)
                .unwrap()
                .p2p()
                .serve_at(LISTENER_PATH, listener)
                .unwrap()
                .serve_at(LISTENER_PATH, map)
                .unwrap();
            if allow_dmabuf {
                builder = builder.serve_at(LISTENER_PATH, dmabuf2).unwrap();
            }
            builder.build().unwrap()
        });
        let qemu = zbus::blocking::connection::Builder::async_io_unix_stream(qemu).p2p().build().unwrap();
        (shared, served.join().unwrap(), qemu)
    }

    const LISTENER: Option<&str> = Some("org.qemu.Display1.Listener");
    const MAP: Option<&str> = Some("org.qemu.Display1.Listener.Unix.Map");
    const DMABUF2: Option<&str> = Some("org.qemu.Display1.Listener.Unix.ScanoutDMABUF2");

    #[test]
    fn a_dmabuf_scanout_then_disable_and_update_keep_the_slot() {
        let (shared, _ours, qemu) = listener_and_qemu(true, None);
        let fd = rustix::fs::memfd_create("dmabuf-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let zfd = ZbusFd::from(fd);
        let scanout = (
            vec![zfd],
            0u32,
            0u32,
            1920u32,
            1080u32,
            vec![0u32],
            vec![7680u32],
            1u32,
            0x34325258u32,
            1920u32,
            1080u32,
            0u64,
            false,
        );
        qemu.call_method(None::<&str>, LISTENER_PATH, DMABUF2, "ScanoutDMABUF2", &scanout).unwrap();

        let mut frames = DbusFrames { shared, alive: Arc::new(AtomicBool::new(true)), allow_dmabuf: true };
        let slot = frames.newest_slot().expect("initial dmabuf scanout should be dirty");
        assert_ne!(slot.generation & DMABUF_GENERATION_BIT, 0);
        assert_eq!(slot.descriptor.width, 1920);
        assert_eq!(slot.descriptor.height, 1080);
        assert_eq!(slot.descriptor.stride, 7680);
        assert_eq!(slot.descriptor.format, Format { fourcc: 0x34325258, modifier: 0 });
        assert!(frames.newest_slot().is_none());

        // Page-flip buffer release calls Disable; UpdateDMABUF must still mark the active slot dirty.
        qemu.call_method(None::<&str>, LISTENER_PATH, LISTENER, "Disable", &()).unwrap();
        qemu.call_method(
            None::<&str>,
            LISTENER_PATH,
            LISTENER,
            "UpdateDMABUF",
            &(0i32, 0i32, 1920i32, 1080i32),
        )
        .unwrap();
        assert!(frames.newest_slot().is_some());

        // Switching back to a CPU Scanout clears the dmabuf slot.
        let picture = vec![0u8; 32];
        qemu.call_method(
            None::<&str>,
            LISTENER_PATH,
            LISTENER,
            "Scanout",
            &(4u32, 2u32, 16u32, PIXMAN_X8R8G8B8, picture),
        )
        .unwrap();
        assert!(frames.newest_slot().is_none());
        assert!(frames.newest_cpu().is_some());
    }

    #[test]
    fn a_scanout_then_an_update_through_dbus_land_in_the_picture() {
        let (shared, _ours, qemu) = listener_and_qemu(true, None);
        let picture: Vec<u8> = (0..32).collect();
        let scanout = (4u32, 2u32, 16u32, PIXMAN_X8R8G8B8, picture.clone());
        qemu.call_method(None::<&str>, LISTENER_PATH, LISTENER, "Scanout", &scanout).unwrap();
        let update = (1i32, 1i32, 2i32, 1i32, 8u32, 0u32, vec![9u8; 8]);
        qemu.call_method(None::<&str>, LISTENER_PATH, LISTENER, "Update", &update).unwrap();
        let shared = shared.lock().unwrap();
        let surface = shared.surface.as_ref().unwrap();
        assert_eq!((surface.width, surface.height, surface.stride), (4, 2, 16));
        assert_eq!(surface.pixels[..20], picture[..20]);
        assert_eq!(surface.pixels[20..28], [9; 8]);
        assert_eq!(surface.pixels[28..], picture[28..]);
        assert!(shared.dirty);
    }

    #[test]
    fn unsupported_dmabuf_geometry_and_cpu_only_interfaces() {
        let (shared, _ours, qemu) = listener_and_qemu(true, None);
        let frames = DbusFrames { shared, alive: Arc::new(AtomicBool::new(true)), allow_dmabuf: true };
        let fd = rustix::fs::memfd_create("dmabuf-y0", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let scanout = (
            vec![ZbusFd::from(fd)],
            0u32,
            0u32,
            1920u32,
            1080u32,
            vec![0u32],
            vec![7680u32],
            1u32,
            0x34325258u32,
            1920u32,
            1080u32,
            0u64,
            true,
        );
        qemu.call_method(None::<&str>, LISTENER_PATH, DMABUF2, "ScanoutDMABUF2", &scanout).unwrap();
        assert!(frames.dmabuf_unsupported().is_some());

        let (_shared2, _ours2, qemu2) = listener_and_qemu(false, None);
        let reply = qemu2
            .call_method(
                None::<&str>,
                LISTENER_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.qemu.Display1.Listener", "Interfaces"),
            )
            .unwrap();
        let ifaces: zbus::zvariant::OwnedValue = reply.body().deserialize().unwrap();
        let ifaces: Vec<String> = ifaces.try_into().unwrap();
        assert_eq!(ifaces, vec![LISTENER_MAP.to_owned()]);
    }

    #[test]
    fn dmabuf_retry_waits_for_fallback_size_before_mode_change() {
        let (shared, _ours, qemu) = listener_and_qemu(false, Some((1920, 1080)));
        let frames = DbusFrames { shared, alive: Arc::new(AtomicBool::new(true)), allow_dmabuf: false };

        let send_map = |width: u32, height: u32| {
            let fd = rustix::fs::memfd_create("map-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
            let stride = width * 4;
            let _ = rustix::fs::ftruncate(&fd, u64::from(stride) * u64::from(height));
            let args = (ZbusFd::from(fd), 0u32, width, height, stride, PIXMAN_X8R8G8B8);
            qemu.call_method(None::<&str>, LISTENER_PATH, MAP, "ScanoutMap", &args).unwrap();
        };

        // Initial 2D console surface on reconnect has a different size and must not bounce back.
        send_map(640, 480);
        assert!(!frames.dmabuf_retry());

        // GL readback reaches the fallback mode: still no retry.
        send_map(1920, 1080);
        assert!(!frames.dmabuf_retry());

        // Real mode change away from the fallback size arms the retry.
        send_map(2560, 1440);
        assert!(frames.dmabuf_retry());
    }
}
