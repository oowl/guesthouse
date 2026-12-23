//! The viewer's connections to the machine's frames and input, and each new frame on every window.

use super::dispatch::apply_hover_cursor;
use super::hub::AppWindowsHub;
use super::plan::{Presence, waits_for_picture};
use super::view::{AppView, ViewRole};
use crate::frames::dmabuf_feedback;
use crate::frames::slot_hold::HeldFrame;
use crate::frames::socket_frames::SocketFrames;
use crate::frames::{CursorUpdate, FrameSource};
use calloop::generic::Generic;
use calloop::{Interest, Mode, PostAction};
use guesthouse_app_core::app_windows::{Size, State, modes};
use guesthouse_app_core::input::{Guest, INPUT_SOCKET, TABLET};
use std::time::Instant;

impl AppWindowsHub {
    pub(super) fn ensure_connections(&mut self) {
        if modes::screen_open(&self.context, self.run_slot).unwrap_or(false) {
            if modes::screen_open_settled(&self.context, self.run_slot) {
                self.running = false;
            }
            return;
        }
        if self.guest_input.as_ref().is_some_and(|g| !g.alive()) {
            self.guest_input = None;
            self.guest_tablet_primed = false;
        }
        if self.guest_input.is_none()
            && let Ok(g) = Guest::connect(&self.run_folder.join(INPUT_SOCKET))
        {
            self.guest_input = Some(g);
            self.guest_tablet_primed = false;
        }
        if !self.guest_tablet_primed
            && let Some(g) = self.guest_input.as_mut()
            && g.knows_mice()
        {
            g.point_with(TABLET);
            g.flush();
            self.guest_tablet_primed = true;
        }
        if self.gpu_socket.as_ref().is_some_and(|s| !s.alive()) {
            if self.gpu_socket.as_ref().is_some_and(SocketFrames::sync_rejected) {
                self.sync_allowed = false;
                self.log("frames: daemon does not support explicit sync; reconnecting with implicit sync");
            }
            if let Some(tok) = self.socket_fd_token.take() {
                self.loop_handle.remove(tok);
            }
            self.gpu_socket = None;
        }
        if self.gpu_socket.is_none() {
            let rate = self.outputs.values().map(|o| o.refresh_mhz).max().unwrap_or(60_000);
            let peak = self.colour.peak_nits_for(None);
            let offered = dmabuf_feedback::offered_formats(&self.default_tranches);
            // Multiple app-window surfaces share each `HeldFrame` simultaneously (and re-commit on
            // configure/crop changes), so they cannot share a single per-frame DRM syncobj release
            // timeline point. Keep zero-copy tiled dmabufs with implicit sync + `BufferHolds`
            // refcounting until every surface has released its `wl_buffer`.
            if let Ok(sock) = SocketFrames::connect(
                &self.run_folder,
                offered,
                rate,
                peak,
                self.memory_frames,
                self.wants_tiles,
                false,
                Some(self.release_ping.clone()),
            ) {
                self.gpu_socket = Some(sock);
                self.register_socket_wake();
            }
        }
    }

    pub(super) fn register_socket_wake(&mut self) {
        if let Some(tok) = self.socket_fd_token.take() {
            self.loop_handle.remove(tok);
        }
        let dup = self
            .gpu_socket
            .as_ref()
            .and_then(|s| s.wake_fd())
            .and_then(|fd| rustix::io::fcntl_dupfd_cloexec(fd, 0).ok());
        if let Some(dup) = dup
            && let Ok(tok) = self.loop_handle.insert_source(
                Generic::new(dup, Interest::READ, Mode::Level),
                |_, _, h: &mut Self| {
                    h.pump_frames();
                    Ok(PostAction::Continue)
                },
            )
        {
            self.socket_fd_token = Some(tok);
        }
    }

    pub(super) fn pump_frames(&mut self) {
        if let Some(sock) = self.gpu_socket.as_mut() {
            sock.keep_up();
            if !sock.alive() && modes::screen_open(&self.context, self.run_slot).unwrap_or(false) {
                self.running = false;
                return;
            }
        }
        let now = Instant::now();
        let unlisted: Vec<_> = self.views.values_mut().filter_map(|v| v.own.settle_unlisted(now)).collect();
        unlisted.iter().for_each(|note| self.log(&note.text));
        // Fallback tiled -> linear -> memory if any OwnSurface had dmabuf failure.
        if self.views.values().any(|v| v.own.dmabuf_failed) {
            if let Some(tok) = self.socket_fd_token.take() {
                self.loop_handle.remove(tok);
            }
            for v in self.views.values_mut() {
                v.own.dmabuf_failed = false;
                v.own.release_all();
            }
            if self.wants_tiles {
                self.log("frames: compositor refused tiled dmabuf; falling back to linear dmabuf");
                self.wants_tiles = false;
                self.gpu_socket = None;
                self.ensure_connections();
            } else if !self.memory_frames {
                self.log("frames: compositor refused linear dmabuf; falling back to memory frames");
                self.memory_frames = true;
                self.gpu_socket = None;
                self.ensure_connections();
            }
        }

        if let Some(rs) = self.gpu_socket.as_mut().and_then(FrameSource::take_ring_sync) {
            if let Some(mgr) = &self.syncobj_mgr {
                let qh = self.qh.clone();
                for view in self.views.values_mut() {
                    view.own.import_sync_timelines(mgr, &rs, &qh);
                }
            }
            self.ring_sync = Some(rs);
        }

        if let Some(upd) = self.gpu_socket.as_mut().and_then(FrameSource::take_cursor_update) {
            match upd {
                CursorUpdate::Hidden => self.seat.set_guest_cursor(None, true),
                CursorUpdate::Picture(pic) => self.seat.set_guest_cursor(Some(pic), false),
            }
            if let Some(sid) = self.seat.pointer_surface_id {
                let (x, y) = (self.seat.pointer_x, self.seat.pointer_y);
                let qh = self.qh.clone();
                apply_hover_cursor(self, sid, x, y, &qh);
            }
        }

        if let Some(slot) = self.gpu_socket.as_mut().and_then(FrameSource::newest_slot) {
            self.on_frame(HeldFrame::new(slot), Instant::now());
        } else if self
            .left_out
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() >= self.between.still_for(Instant::now()))
            && let Some((frame, came)) = self.left_out.take()
        {
            self.on_frame(frame, came);
        }
    }

    /// A new frame on every window, one after the other with nothing between, so the windows of one
    /// program change together. One from between two modes of the guest's screen is left out, and each
    /// window keeps the picture it has.
    fn on_frame(&mut self, frame: HeldFrame, came: Instant) {
        let started = Instant::now();
        let (w, h) = frame.size();
        let size = Size { w, h };
        self.between.frame_came(size, came);
        let screen = self.link.client.model().screen();
        if screen.w > 0 {
            self.between.layout_is(self.link.client.model().seq());
            if self.between.holds(size, screen, started) {
                self.left_out = Some((frame, came));
                return;
            }
        }
        self.left_out = None;
        self.screen_size = size;
        self.latest_frame = Some(frame);
        self.latest_frame_at = came;
        let sids: Vec<u32> = self.views.keys().copied().collect();
        for sid in sids {
            self.redraw_view(sid);
        }
        self.frames_sent += 1;
        self.bench.record_recv_to_commit(started.elapsed());
    }

    /// Has the preview picture taken from the newest frame once one is due, also when the guest draws no
    /// more. With no window open the guest's screen is empty, and the picture from before says more.
    pub(super) fn keep_preview(&mut self) {
        let shows_window =
            |view: &AppView| view.is_window() && view.committed && view.cell.state != State::Minimized;
        if !self.views.values().any(shows_window) || self.between.may_be_black(Instant::now()) {
            return;
        }
        if let Some(frame) = &self.latest_frame {
            let sdr_white_nits = self.gpu_socket.as_ref().and_then(FrameSource::sdr_white_nits);
            self.preview.frame_stays(frame, self.latest_frame_at, sdr_white_nits);
        }
    }

    /// Shows the windows that wait for a picture of their own, once there is one, and any that has
    /// waited too long as it is. That is not between two modes: it would be empty until a frame is shown
    /// again.
    pub(super) fn show_waiting(&mut self) {
        let is_between = self.between.leaves_out(Instant::now());
        let waiting: Vec<(u32, bool)> = self
            .views
            .iter()
            .filter(|(_, view)| view.configured && !view.committed)
            .map(|(&sid, view)| (sid, view.waited_too_long() && !is_between))
            .collect();
        for (sid, too_long) in waiting {
            self.redraw_view(sid);
            if too_long {
                self.map_view(sid);
            }
        }
    }

    /// Puts a window on the screen, with its picture if that has come.
    pub(super) fn map_view(&mut self, sid: u32) {
        // A dialog comes after the window it belongs to: a compositor that tiles decides by the parent
        // a window has as it comes up, and takes none that isn't up itself.
        if self.owner_is_coming(sid) {
            return;
        }
        self.apply_pending_parents();
        let (Some(compositor), Some(view)) = (self.compositor.clone(), self.views.get_mut(&sid)) else {
            return;
        };
        if view.committed || !view.configured {
            return;
        }
        view.map(&compositor, &self.qh);
        let up =
            format!("app windows: {} is up after {} ms", view.cell.id, view.opened_at.elapsed().as_millis());
        // One that is minimized in the guest from the first the host hears of it opens that way.
        if view.cell.state == State::Minimized
            && let ViewRole::Toplevel { toplevel, can_minimize: true, .. } = &view.role
        {
            toplevel.set_minimized();
            view.presence = Presence::Minimizing;
        }
        self.log(&up);
        self.activate_opened(sid);
    }

    fn owner_is_coming(&self, sid: u32) -> bool {
        let owner = self.views.get(&sid).and_then(|view| match &view.role {
            ViewRole::Toplevel { owner_pending, .. } => owner_pending.as_ref(),
            _ => None,
        });
        owner
            .and_then(|id| self.by_cell.get(id))
            .and_then(|sid| self.views.get(sid))
            .is_some_and(|owner| !owner.committed && !owner.waited_too_long())
    }

    pub(super) fn redraw_view(&mut self, sid: u32) {
        let (Some(frame), Some(comp)) = (&self.latest_frame, self.compositor.clone()) else {
            return;
        };
        // The frame there is belongs to the layout before this one, and this cell would cut it wrong.
        if self.between.leaves_out(Instant::now()) {
            return;
        }
        let (w, h) = frame.size();
        let screen = Size { w, h };
        // One that isn't up yet comes up on the screen that is on its way, and not in the black before it.
        // And not with a frame from before it was there. With no other window open that one is black, and a
        // Windows that has just started took a second to send the next (seen with the first program).
        let now = Instant::now();
        if let Some(view) = self.views.get(&sid)
            && !view.committed
            && !view.cell.popup
            && !view.waited_too_long()
            && (self.size_follow.is_changing(screen, now)
                || waits_for_picture(
                    view.is_new,
                    view.opened_at.elapsed(),
                    view.opened_at.checked_duration_since(self.latest_frame_at),
                    self.between.may_be_black(now),
                ))
        {
            return;
        }
        let sdr_nits = self.gpu_socket.as_ref().and_then(FrameSource::sdr_white_nits);
        let shm = self.shm.clone();
        let dm = self.dmabuf.clone();
        let pres = self.presentation.clone();
        let qh = self.qh.clone();
        let mut ready = false;
        if let Some(view) = self.views.get_mut(&sid) {
            ready = view.show_frame(
                frame,
                screen,
                &comp,
                shm.as_ref(),
                dm.as_ref(),
                pres.as_ref(),
                &self.colour,
                sdr_nits,
                &qh,
            );
        }
        if ready {
            self.map_view(sid);
        }
    }
}
