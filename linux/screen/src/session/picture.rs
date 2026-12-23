//! Whose picture the screen shows: QEMU's own, or the guest's frames from its GPU.
//!
//! Firmware, a boot menu, Windows' recovery screen and a Linux guest's boot text are all drawn on
//! QEMU's display, before the guest's driver sends a frame of its own. So a machine with a GPU shows
//! QEMU's picture from each start and restart until its own frames come, and those win from then on.

use super::ScreenSession;
use crate::frames::dbus_frames::DbusFrames;
use crate::frames::vmm_frames::{self, VmmFrames};
use crate::frames::{CpuFrame, CursorUpdate, FrameRoute, FrameSource, SlotFrame};
use guesthouse_app_core::vm_args::DISPLAY_SOCKET;

impl ScreenSession {
    /// Whether QEMU's picture is the one to show now.
    pub fn shows_qemu(&self) -> bool {
        self.route.shows_qemu(self.booting)
    }

    /// The guest restarted, or its QEMU did, so its own frames stop until its driver is up again.
    pub(super) fn guest_restarted(&mut self) {
        if !std::mem::replace(&mut self.booting, true) && self.route != FrameRoute::QemuDisplay {
            self.log("frames: the guest restarted, so QEMU's picture shows until its own frames come");
        }
    }

    /// Picks up QEMU's display while its picture is the one to show, and a restarted one.
    pub(super) fn follow_qemu(&mut self, wake: Option<calloop::ping::Ping>) {
        if !self.shows_qemu() {
            return;
        }
        if let Some(path) = vmm_frames::socket_in(&self.run_folder, self.route) {
            if self.vmm_display.as_ref().is_none_or(|vmm| !vmm.alive()) {
                self.vmm_display = VmmFrames::connect(&path, wake).ok();
            }
            return;
        }
        let want_dmabuf = self.qemu_dmabuf_allowed && !self.memory_frames;
        if let Some(q) = &self.qemu_display {
            if let Some((w, h, reason)) = q.dmabuf_unsupported() {
                self.qemu_dmabuf_fallback_size = Some((w, h));
                self.log(&format!(
                    "frames: QEMU dmabuf scanout unsupported ({reason}); reconnecting with CPU readback"
                ));
                self.qemu_display = None;
            } else if !q.alive()
                || (q.allows_dmabuf() && !want_dmabuf)
                || (!q.allows_dmabuf() && want_dmabuf && q.dmabuf_retry())
            {
                if !q.allows_dmabuf() && q.dmabuf_retry() {
                    self.qemu_dmabuf_fallback_size = None;
                    self.log("frames: QEMU display mode changed; retrying dmabuf scanout");
                }
                self.qemu_display = None;
            }
        }
        if self.qemu_display.is_none() {
            let path = self.run_folder.join(DISPLAY_SOCKET);
            if path.exists() {
                let allow_dmabuf = want_dmabuf && self.qemu_dmabuf_fallback_size.is_none();
                self.qemu_display =
                    Some(DbusFrames::connect(path, wake, allow_dmabuf, self.qemu_dmabuf_fallback_size));
            }
        }
    }

    /// Whether QEMU's active display listener is advertising `ScanoutDMABUF2`.
    pub fn qemu_uses_dmabuf(&self) -> bool {
        self.shows_qemu() && self.qemu_display.as_ref().is_some_and(DbusFrames::allows_dmabuf)
    }

    /// Whether QEMU's active display listener needs to reconnect (unsupported dmabuf or mode-change retry).
    pub fn qemu_dmabuf_unsupported(&self) -> bool {
        let want_dmabuf = self.qemu_dmabuf_allowed && !self.memory_frames;
        self.qemu_display.as_ref().is_some_and(|q| {
            q.dmabuf_unsupported().is_some() || (!q.allows_dmabuf() && want_dmabuf && q.dmabuf_retry())
        })
    }

    /// Disables QEMU D-Bus dmabuf scanouts and drops the current listener so `follow_qemu`
    /// reconnects without `ScanoutDMABUF2` (falling back to CPU readback).
    pub fn disable_qemu_dmabuf(&mut self, reason: &str) {
        if self.qemu_dmabuf_allowed {
            self.qemu_dmabuf_allowed = false;
            self.log(reason);
        }
        if self.qemu_display.as_ref().is_some_and(DbusFrames::allows_dmabuf) {
            self.qemu_display = None;
        }
    }

    /// The guest's newest frame of its own, if a new one came. From the first one on, QEMU's picture
    /// is let go: its display costs QEMU a copy of every change for as long as someone listens.
    pub fn newest_own_slot(&mut self) -> Option<SlotFrame> {
        let slot = self
            .gpu_socket
            .as_mut()
            .and_then(FrameSource::newest_slot)
            .or_else(|| self.forwarded_frames.as_mut().and_then(FrameSource::newest_slot))?;
        self.last_cpu_frame = None;
        if std::mem::take(&mut self.booting) && self.route != FrameRoute::QemuDisplay {
            self.qemu_display = None;
            self.vmm_display = None;
            self.log("frames: the guest's own frames came, so they take over from QEMU's picture");
        }
        Some(slot)
    }

    /// QEMU's newest dmabuf scanout, if its picture is the one to show and it changed.
    pub fn newest_qemu_slot(&mut self) -> Option<SlotFrame> {
        if !self.shows_qemu() {
            return None;
        }
        let slot = self.qemu_display.as_mut().and_then(FrameSource::newest_slot)?;
        self.last_cpu_frame = None;
        Some(slot)
    }

    /// QEMU's newest frame, if its picture is the one to show and it changed.
    pub fn newest_qemu_frame(&mut self) -> Option<CpuFrame> {
        if !self.shows_qemu() {
            return None;
        }
        self.vmm_display
            .as_mut()
            .and_then(FrameSource::newest_cpu)
            .or_else(|| self.qemu_display.as_mut().and_then(FrameSource::newest_cpu))
    }

    /// The guest's pointer, from the source that has one. On a machine with a GPU that is never
    /// QEMU's display: its unused plain screen says its pointer is hidden, and that would hide the
    /// guest's real one.
    pub fn take_cursor_update(&mut self) -> Option<CursorUpdate> {
        if self.route == FrameRoute::QemuDisplay {
            self.qemu_display.as_mut().and_then(FrameSource::take_cursor_update)
        } else {
            self.gpu_socket.as_mut().and_then(FrameSource::take_cursor_update)
        }
    }
}
