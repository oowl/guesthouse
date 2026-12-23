//! Detached Wayland overlay subsurfaces (pill bar + More menu, performance HUD, toast / remote
//! notice, Force Off confirmation modal, booting spinner, and captured guest cursor).
//!
//! Each overlay sits on its own `wl_subsurface` placed above the picture subsurface and detaches
//! (`attach(None, 0, 0); commit()`) whenever hidden so ZERO overlay surfaces block direct scanout!

use crate::bar_paint::Painter;
use crate::bar_state::BarState;
use crate::frames::guest_cursor::CursorPicture;
use crate::wayland::shm_pool::{ShmBufferTag, ShmPool};
use guesthouse_basics::theme::ThemePalette;
use guesthouse_frame_socket::CursorMove;
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_region::WlRegion, wl_shm::WlShm,
    wl_shm_pool::WlShmPool, wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{Dispatch, QueueHandle};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};

struct Layer {
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: Option<WpViewport>,
    shm: ShmPool,
    visible: bool,
    last_pos: Option<(i32, i32)>,
}

impl Layer {
    fn new<D>(
        compositor: &WlCompositor,
        subcompositor: &WlSubcompositor,
        viewporter: Option<&WpViewporter>,
        parent: &WlSurface,
        above: &WlSurface,
        qh: &QueueHandle<D>,
    ) -> Self
    where
        D: Dispatch<WlSurface, ()>
            + Dispatch<WlSubsurface, ()>
            + Dispatch<WpViewport, ()>
            + Dispatch<WlRegion, ()>
            + 'static,
    {
        let surface = compositor.create_surface(qh, ());
        let empty = compositor.create_region(qh, ());
        surface.set_input_region(Some(&empty));
        empty.destroy();
        let subsurface = subcompositor.get_subsurface(&surface, parent, qh, ());
        subsurface.place_above(above);
        subsurface.set_desync();
        let viewport = viewporter.map(|vp| vp.get_viewport(&surface, qh, ()));
        Self { surface, subsurface, viewport, shm: ShmPool::new(), visible: false, last_pos: None }
    }

    /// Shows `pm` at `(x_log, y_log)`. Returns `true` if `set_position` changed (caller must
    /// commit the parent `wl_surface` so the compositor applies the double-buffered position).
    #[allow(clippy::too_many_arguments)]
    fn show_pixmap<D>(
        &mut self,
        shm: &WlShm,
        qh: &QueueHandle<D>,
        pm: &tiny_skia::Pixmap,
        x_log: i32,
        y_log: i32,
        w_log: i32,
        h_log: i32,
    ) -> bool
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ShmBufferTag> + 'static,
    {
        let Some(buf) = self.shm.upload_pixmap(shm, qh, pm) else { return false };
        let moved = self.last_pos != Some((x_log, y_log));
        if moved {
            self.subsurface.set_position(x_log, y_log);
            self.last_pos = Some((x_log, y_log));
        }
        if let Some(vp) = &self.viewport {
            vp.set_destination(w_log.max(1), h_log.max(1));
        }
        self.surface.attach(Some(&buf), 0, 0);
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        self.visible = true;
        moved
    }

    fn hide(&mut self) {
        if self.visible {
            self.surface.attach(None, 0, 0);
            self.surface.commit();
            self.visible = false;
        }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        if let Some(vp) = self.viewport.take() {
            vp.destroy();
        }
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

pub struct OverlayLayers {
    spinner: Layer,
    hud: Layer,
    bar: Layer,
    toast: Layer,
    confirm: Layer,
    captured_cursor: Layer,
    cursor_uploaded_gen: Option<u64>,
    cursor_last_size: Option<(i32, i32)>,
}

impl OverlayLayers {
    pub fn new<D>(
        compositor: &WlCompositor,
        subcompositor: &WlSubcompositor,
        viewporter: Option<&WpViewporter>,
        parent: &WlSurface,
        picture: &WlSurface,
        qh: &QueueHandle<D>,
    ) -> Self
    where
        D: Dispatch<WlSurface, ()>
            + Dispatch<WlSubsurface, ()>
            + Dispatch<WpViewport, ()>
            + Dispatch<WlRegion, ()>
            + 'static,
    {
        let spinner = Layer::new(compositor, subcompositor, viewporter, parent, picture, qh);
        let hud = Layer::new(compositor, subcompositor, viewporter, parent, &spinner.surface, qh);
        let bar = Layer::new(compositor, subcompositor, viewporter, parent, &hud.surface, qh);
        let toast = Layer::new(compositor, subcompositor, viewporter, parent, &bar.surface, qh);
        let confirm = Layer::new(compositor, subcompositor, viewporter, parent, &toast.surface, qh);
        let captured_cursor = Layer::new(compositor, subcompositor, viewporter, parent, &confirm.surface, qh);
        Self {
            spinner,
            hud,
            bar,
            toast,
            confirm,
            captured_cursor,
            cursor_uploaded_gen: None,
            cursor_last_size: None,
        }
    }

    /// Synchronizes all detached overlay subsurfaces. Returns `true` if any subsurface position
    /// changed and the caller must commit the parent `wl_surface` to apply `set_position`.
    #[allow(clippy::too_many_arguments)]
    pub fn sync<D>(
        &mut self,
        painter: &mut Painter,
        state: &mut BarState,
        palette: &ThemePalette,
        shm: &WlShm,
        win_w: i32,
        win_h: i32,
        scale: f32,
        spinner_phase: f32,
        qh: &QueueHandle<D>,
    ) -> bool
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ShmBufferTag> + 'static,
    {
        if win_w <= 0 || win_h <= 0 {
            return false;
        }
        let wf = win_w as f32;
        let hf = win_h as f32;
        painter.layout_bar(state, wf);
        let mut parent_commit = false;

        // 1. Spinner (only while waiting for first frame and no remote notice).
        if !state.has_picture && state.remote_notice.is_none() {
            if let Some(pm) = painter.paint_spinner_overlay(palette, scale, spinner_phase) {
                parent_commit |=
                    self.spinner.show_pixmap(shm, qh, &pm, (win_w - 64) / 2, (win_h - 64) / 2, 64, 64);
            }
        } else {
            self.spinner.hide();
        }

        // 2. Performance overlay HUD.
        if state.overlay_on && !state.overlay_text.is_empty() {
            if let Some((pm, x, y)) = painter.paint_hud_overlay(&state.overlay_text, palette, scale) {
                let w = (pm.width() as f32 / scale).round() as i32;
                let h = (pm.height() as f32 / scale).round() as i32;
                parent_commit |= self.hud.show_pixmap(shm, qh, &pm, x, y, w, h);
            }
        } else {
            self.hud.hide();
        }

        // 3. Floating pill bar + More menu.
        if let Some((pm, x, y)) = painter.paint_bar_overlay(state, palette, wf, hf, scale) {
            let w = (pm.width() as f32 / scale).round() as i32;
            let h = (pm.height() as f32 / scale).round() as i32;
            parent_commit |= self.bar.show_pixmap(shm, qh, &pm, x, y, w, h);
        } else {
            self.bar.hide();
        }

        // 4. Toast or remote-view notice.
        let notice = state
            .toast
            .as_ref()
            .map(|t| (t.text.as_str(), false))
            .or_else(|| state.remote_notice.as_deref().map(|t| (t, true)));
        if let Some((text, centered)) = notice {
            if let Some((pm, w_log, h_log)) = painter.paint_toast_overlay(text, palette, scale) {
                let x = (win_w - w_log as i32) / 2;
                let y =
                    if centered { (win_h - h_log as i32) / 2 } else { (win_h - h_log as i32 - 24).max(8) };
                parent_commit |= self.toast.show_pixmap(shm, qh, &pm, x, y, w_log as i32, h_log as i32);
            }
        } else {
            self.toast.hide();
        }

        // 5. Force Off confirmation modal.
        if let Some(pm) = painter.paint_confirm_overlay(state, palette, wf, hf, scale) {
            parent_commit |= self.confirm.show_pixmap(shm, qh, &pm, 0, 0, win_w, win_h);
        } else {
            self.confirm.hide();
        }
        parent_commit
    }

    /// Takes every overlay down, for when the picture's own surface has them painted in from now on.
    pub fn hide_all(&mut self) {
        for layer in [
            &mut self.spinner,
            &mut self.hud,
            &mut self.bar,
            &mut self.toast,
            &mut self.confirm,
            &mut self.captured_cursor,
        ] {
            layer.hide();
        }
        self.cursor_uploaded_gen = None;
    }

    /// Marks the captured cursor's surface as changed, once its parent has taken the new position. A
    /// commit that only moves a subsurface leaves nothing damaged, and the compositor need not draw the
    /// move until the cursor's own surface changes, so over a still picture the cursor stayed put.
    pub fn damage_captured_cursor(&self) {
        if self.captured_cursor.visible {
            self.captured_cursor.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            self.captured_cursor.surface.commit();
        }
    }

    /// Shows or hides the guest hardware cursor rendered on its own subsurface during capture.
    /// Returns `true` if `set_position` changed and the caller must commit the parent `wl_surface`.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_captured_cursor<D>(
        &mut self,
        shm: &WlShm,
        cursor: Option<&(CursorPicture, CursorMove)>,
        cursor_gen: u64,
        pic_x: i32,
        pic_y: i32,
        pic_w: i32,
        pic_h: i32,
        frame_size: Option<(i32, i32)>,
        qh: &QueueHandle<D>,
    ) -> bool
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, ShmBufferTag> + 'static,
    {
        let Some((pic, pos)) = cursor else {
            self.captured_cursor.hide();
            self.cursor_uploaded_gen = None;
            return false;
        };
        if !pos.visible || pic.width == 0 || pic.height == 0 {
            self.captured_cursor.hide();
            self.cursor_uploaded_gen = None;
            return false;
        }
        let (fw, fh) = frame_size.unwrap_or((pic_w.max(1), pic_h.max(1)));
        let sx = f64::from(pic_w.max(1)) / f64::from(fw.max(1));
        let sy = f64::from(pic_h.max(1)) / f64::from(fh.max(1));
        // `pos.x` and `pos.y` are the cursor image's top-left corner in guest pixels.
        let lx = pic_x + (f64::from(pos.x) * sx).round() as i32;
        let ly = pic_y + (f64::from(pos.y) * sy).round() as i32;
        let lw = (f64::from(pic.width) * sx).round().max(1.0) as i32;
        let lh = (f64::from(pic.height) * sy).round().max(1.0) as i32;

        let needs_upload = !self.captured_cursor.visible || self.cursor_uploaded_gen != Some(cursor_gen);
        let size_changed = self.cursor_last_size != Some((lw, lh));
        let pos_changed = self.captured_cursor.last_pos != Some((lx, ly));

        if !needs_upload && !size_changed && !pos_changed {
            return false;
        }
        if pos_changed {
            self.captured_cursor.subsurface.set_position(lx, ly);
            self.captured_cursor.last_pos = Some((lx, ly));
        }
        if needs_upload {
            let Some(buf) = self.captured_cursor.shm.upload_cursor(shm, qh, pic) else {
                return pos_changed;
            };
            if let Some(vp) = &self.captured_cursor.viewport {
                vp.set_destination(lw, lh);
            }
            self.captured_cursor.surface.attach(Some(&buf), 0, 0);
            self.captured_cursor.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            self.captured_cursor.surface.commit();
            self.captured_cursor.visible = true;
            self.cursor_uploaded_gen = Some(cursor_gen);
            self.cursor_last_size = Some((lw, lh));
        } else if size_changed {
            if let Some(vp) = &self.captured_cursor.viewport {
                vp.set_destination(lw, lh);
            }
            self.captured_cursor.surface.commit();
            self.cursor_last_size = Some((lw, lh));
        }
        pos_changed
    }
}
