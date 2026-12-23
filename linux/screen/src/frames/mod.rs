//! Frame sources and shared frame buffer helpers (zero GTK).

pub mod buffer_holds;
pub mod crop;
pub mod dbus_frames;
pub mod display_surface;
pub mod dmabuf_feedback;
pub mod forwarded_frames;
pub mod guest_cursor;
pub mod ring;
pub mod screen_frame;
pub mod slot_hold;
pub mod socket_frames;
pub mod stall;
pub mod surface_formats;
pub mod unlisted;
pub mod views_fallback;
pub mod vmm_frames;

use guest_cursor::CursorPicture;
use guesthouse_app_core::machine::Machine;
use guesthouse_app_core::tasks::Status;
use guesthouse_frame_socket::{CursorMove, Descriptor};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::sync::Arc;

const BYTES_PER_PIXEL: usize = 4;

/// Explicit sync timeline points (`wp_linux_drm_syncobj_v1`) for one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncPoints {
    pub acquire: u64,
    pub release: u64,
}

/// Exported DRM syncobj timeline fds (`acquire`, `release`) for one ring generation.
pub struct RingSyncFds {
    pub generation: u32,
    pub acquire: OwnedFd,
    pub release: OwnedFd,
}

/// A GPU dmabuf or memfd ring slot frame.
///
/// Dropping a `SlotFrame` automatically invokes `release` unless ownership was transferred via
/// [`SlotFrame::take_release`], so no code path can silently leak a daemon ring slot.
pub struct SlotFrame {
    pub file: Arc<OwnedFd>,
    pub descriptor: Descriptor,
    pub generation: u32,
    pub slot: u32,
    pub sync: Option<SyncPoints>,
    release: Option<Box<dyn FnOnce() + Send>>,
}

impl SlotFrame {
    pub fn new(
        file: Arc<OwnedFd>,
        descriptor: Descriptor,
        generation: u32,
        slot: u32,
        sync: Option<SyncPoints>,
        release: Box<dyn FnOnce() + Send>,
    ) -> Self {
        Self { file, descriptor, generation, slot, sync, release: Some(release) }
    }

    /// Takes ownership of the release callback so a compositor buffer hold can run it later.
    pub fn take_release(&mut self) -> Box<dyn FnOnce() + Send> {
        self.release.take().unwrap_or_else(|| Box::new(|| {}))
    }
}

impl Drop for SlotFrame {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// CPU pixels in BGRA8888 / BGRX8888 (from QEMU D-Bus display or memory readback).
#[derive(Clone)]
pub struct CpuFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub bgra: Vec<u8>,
}

/// A cursor update from a frame source.
#[derive(Clone)]
pub enum CursorUpdate {
    Hidden,
    Picture(CursorPicture),
}

/// Where a machine's own frames come from, besides QEMU's display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRoute {
    QemuDisplay,
    FrameSocket,
    Forwarded,
}

impl FrameRoute {
    pub fn of(machine: &Machine) -> Self {
        if machine.has_gpu() {
            Self::FrameSocket
        } else if machine.amd_card().is_some() {
            Self::QemuDisplay
        } else if machine.wants_forwarded_gpu() || machine.own_linux_gpu() {
            Self::Forwarded
        } else {
            Self::QemuDisplay
        }
    }

    pub fn now(machine: &Machine, status: &Status) -> Self {
        match Self::of(machine) {
            Self::Forwarded if status.plain_desktop => Self::QemuDisplay,
            route => route,
        }
    }

    /// Whether QEMU's own picture is the one to show. A machine that is booting has no frames of its
    /// own yet, whatever its route: firmware and a boot menu are drawn on QEMU's display.
    pub fn shows_qemu(self, booting: bool) -> bool {
        booting || self == Self::QemuDisplay
    }
}

pub trait FrameSource {
    fn newest_slot(&mut self) -> Option<SlotFrame> {
        None
    }
    fn newest_cpu(&mut self) -> Option<CpuFrame> {
        None
    }
    fn keep_up(&mut self) {}
    fn alive(&self) -> bool;
    fn wake_fd(&self) -> Option<BorrowedFd<'_>> {
        None
    }
    fn sdr_white_nits(&self) -> Option<u32> {
        None
    }
    fn drawn_cursor(&self) -> Option<(CursorPicture, CursorMove)> {
        None
    }
    fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        None
    }
    fn take_ring_sync(&mut self) -> Option<RingSyncFds> {
        None
    }
}

/// Encodes a scaled PNG thumbnail from BGRA/BGRX pixels.
pub fn encode_thumbnail_bgra(
    width: usize,
    height: usize,
    stride: usize,
    bgra: &[u8],
    target_w: usize,
) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || stride < width * BYTES_PER_PIXEL || bgra.len() < stride * height {
        return None;
    }
    let out_w = target_w.min(width).max(1);
    let out_h = (height * out_w / width).max(1);
    // Each pixel is the mean of all those it stands for. Picking one of them makes grain of fine detail.
    let mut rgba = Vec::with_capacity(out_w * out_h * BYTES_PER_PIXEL);
    for y in 0..out_h {
        let rows = y * height / out_h..(y + 1) * height / out_h;
        for x in 0..out_w {
            let columns = x * width / out_w..(x + 1) * width / out_w;
            let mut sums = [0; 3];
            for row in rows.clone() {
                let pixels =
                    &bgra[row * stride..][columns.start * BYTES_PER_PIXEL..columns.end * BYTES_PER_PIXEL];
                for pixel in pixels.as_chunks::<BYTES_PER_PIXEL>().0 {
                    sums[0] += u32::from(pixel[2]);
                    sums[1] += u32::from(pixel[1]);
                    sums[2] += u32::from(pixel[0]);
                }
            }
            let count = (rows.len() * columns.len()) as u32;
            rgba.extend(sums.map(|sum| ((sum + count / 2) / count) as u8));
            rgba.push(255);
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, out_w as u32, out_h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut writer = enc.write_header().ok()?;
    writer.write_image_data(&rgba).ok()?;
    drop(writer);
    Some(out)
}

/// Encodes a thumbnail from a `SlotFrame` when it is a CPU-readable memory slot (`!is_dmabuf`).
pub fn thumbnail_from_slot(slot: &SlotFrame, target_w: usize) -> Option<Vec<u8>> {
    if ring::is_dmabuf(&slot.file) {
        return None;
    }
    let d = slot.descriptor;
    let total = (d.stride as usize).checked_mul(d.height as usize)?;
    let mut bytes = vec![0u8; total];
    let mut done = 0;
    while done < total {
        match rustix::io::pread(slot.file.as_ref(), &mut bytes[done..], d.offset + done as u64) {
            Ok(n) if n > 0 => done += n,
            _ => return None,
        }
    }
    encode_thumbnail_bgra(d.width as usize, d.height as usize, d.stride as usize, &bytes, target_w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_linux_guest_on_the_gpu_shows_forwarded_frames_until_it_says_its_desktop_is_plain() {
        use guesthouse_app_core::machine::Kind;
        let plain = Machine { kind: Kind::Plain, ..Machine::new("fedora", "Fedora", "/d", "/v") };
        let own = Machine { linux_gpu: true, ..plain.clone() };
        let running = Status::default();
        let back_to_plain = Status { plain_desktop: true, ..Status::default() };
        assert_eq!(FrameRoute::now(&plain, &running), FrameRoute::QemuDisplay);
        assert_eq!(FrameRoute::now(&own, &running), FrameRoute::Forwarded);
        assert_eq!(FrameRoute::now(&own, &back_to_plain), FrameRoute::QemuDisplay);
        let windows = Machine { kind: Kind::Windows, ..plain };
        assert_eq!(FrameRoute::now(&windows, &back_to_plain), FrameRoute::FrameSocket);
        let on_amd = Machine { amd_gpu: "0000:7c:00.0".into(), ..own.clone() };
        assert_eq!(FrameRoute::now(&on_amd, &running), FrameRoute::QemuDisplay);
    }

    #[test]
    fn a_machine_with_a_gpu_shows_qemus_picture_only_while_it_boots() {
        for own in [FrameRoute::FrameSocket, FrameRoute::Forwarded] {
            assert!(own.shows_qemu(true), "{own:?}: a boot menu has to be seen");
            assert!(!own.shows_qemu(false), "{own:?}: its own frames win once they come");
        }
        assert!(FrameRoute::QemuDisplay.shows_qemu(true));
        assert!(FrameRoute::QemuDisplay.shows_qemu(false));
    }

    #[test]
    fn a_thumbnail_encodes_valid_png() {
        let stride = 64 * BYTES_PER_PIXEL + 16;
        let pixels = vec![128u8; stride * 36];
        let png_bytes = encode_thumbnail_bgra(64, 36, stride, &pixels, 32).unwrap();
        assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn fine_detail_in_a_thumbnail_is_evened_out() {
        // One white pixel in every nine, at a place that picking single pixels would hit in some and miss
        // in others.
        let (width, height) = (300, 90);
        let pixel = |at: usize| if at % width % 3 == 1 && at / width % 3 == 1 { [255; 4] } else { [0; 4] };
        let bgra: Vec<u8> = (0..width * height).flat_map(pixel).collect();
        let png = encode_thumbnail_bgra(width, height, width * BYTES_PER_PIXEL, &bgra, 50).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut rgba = vec![0; 50 * 15 * BYTES_PER_PIXEL];
        reader.next_frame(&mut rgba).unwrap();
        assert!(rgba.as_chunks::<4>().0.iter().all(|pixel| *pixel == [28, 28, 28, 255]), "{:?}", &rgba[..16]);
    }
}
