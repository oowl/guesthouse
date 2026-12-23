//! Pure-Rust X11 / Xwayland backend built on `calloop` (epoll) + `x11rb` (`dl-libxcb`) +
//! `ash` Vulkan (`VK_KHR_xcb_surface`) + `tiny-skia` single-pass overlay composite.

pub mod clipboard;
pub mod input;
pub mod monitors;
pub mod window;

use crate::bar_paint::Painter;
use crate::frames::screen_frame::{Placement, fit_picture};
use crate::frames::{CursorUpdate, FrameSource, SlotFrame};
use crate::gpu_reset;
use crate::session::ScreenSession;
use crate::session::files_worker::FileEvent;
use crate::session::x11_button_name;
use crate::size;
use crate::vulkan::{PresentError, SurfaceTarget, VulkanPresenter};
use calloop::generic::Generic;
use calloop::signals::{Signal, Signals};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use clipboard::{X11Atoms, X11ClipboardDnd, X11DataEvent};
use guesthouse_app_core::screen::WINDOW_APP_ID;
use guesthouse_app_core::screen::monitors::Monitor;
use input::{X11Input, decode_xi_raw_motion};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, NotifyMode, PropMode, Window, WindowClass,
};
use x11rb::wrapper::ConnectionExt as WrapperExt;
use x11rb::xcb_ffi::XCBConnection;

use window::UiClick;

pub struct X11Screen {
    pub(super) session: ScreenSession,
    pub(super) conn: XCBConnection,
    pub(super) root: Window,
    pub(super) window: Window,
    pub(super) atoms: X11Atoms,
    pub(super) input: X11Input,
    clip: X11ClipboardDnd,
    vulkan: VulkanPresenter,
    painter: Painter,
    loop_handle: LoopHandle<'static, Self>,
    socket_fd_token: Option<RegistrationToken>,
    release_ping: calloop::ping::Ping,
    qemu_ping: calloop::ping::Ping,
    monitors: Vec<Monitor>,
    pub(super) width: i32,
    pub(super) height: i32,
    normal_width: i32,
    normal_height: i32,
    pub(super) fullscreen: bool,
    pub(super) maximized: bool,
    pub(super) placement: Placement,
    pub(super) overlay_dirty: bool,
    spinner_phase: f32,
    rel_rem_x: f64,
    rel_rem_y: f64,
    pointer_x: f32,
    pointer_y: f32,
    bar_button_down: bool,
    last_slot: Option<SlotFrame>,
    wants_tiles: bool,
}

impl X11Screen {
    pub fn run(
        mut session: ScreenSession,
        signals: Option<Signals>,
        activate_rx: calloop::channel::Channel<crate::bus::Activation>,
        clipboard_rx: calloop::channel::Channel<String>,
        files_rx: calloop::channel::Channel<FileEvent>,
    ) -> Result<(), String> {
        let (conn, screen_num) = XCBConnection::connect(None).map_err(|e| format!("x11 connect: {e}"))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let atoms = X11Atoms::intern(&conn)?;

        let init_w = session.opened.width.max(320) as u16;
        let init_h = session.opened.height.max(200) as u16;
        let window = conn.generate_id().map_err(|e| e.to_string())?;
        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE
            | EventMask::PROPERTY_CHANGE;
        let aux = CreateWindowAux::new().background_pixel(screen.black_pixel).event_mask(mask);
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            init_w,
            init_h,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &aux,
        )
        .map_err(|e| format!("create_window: {e}"))?;

        // Set window title, WM_CLASS, WM_DELETE_WINDOW, borderless Motif hints, and XDND awareness.
        let _ = conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            session.machine.name.as_bytes(),
        );
        let _ = conn.change_property8(
            PropMode::REPLACE,
            window,
            atoms.net_wm_name,
            atoms.utf8_string,
            session.machine.name.as_bytes(),
        );
        let wm_class = format!("guesthouse-screen\0{WINDOW_APP_ID}\0");
        let _ = conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            wm_class.as_bytes(),
        );
        let _ = conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.wm_protocols,
            AtomEnum::ATOM,
            &[atoms.wm_delete_window],
        );
        // Motif hints: flags = 2 (decorations), decorations = 0 (client-side pill bar).
        let _ = conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.motif_wm_hints,
            atoms.motif_wm_hints,
            &[2, 0, 0, 0, 0],
        );

        window::set_min_size_hints(&conn, window, 320, 200);

        let clip = X11ClipboardDnd::new();
        clip.advertise_xdnd(&conn, window, &atoms);
        conn.map_window(window).map_err(|e| format!("map_window: {e}"))?;
        conn.flush().map_err(|e| format!("x11 flush: {e}"))?;

        let input = X11Input::new(&conn, root);
        let monitors = monitors::list_monitors(&conn, root);
        session.bar.rebuild_menu(&monitors);

        let vulkan = VulkanPresenter::new(
            SurfaceTarget::Xcb { connection: conn.get_raw_xcb_connection(), window },
            u32::from(init_w),
            u32::from(init_h),
            &session.guest_card_pci,
        )?;
        session.log(&format!(
            "x11: Vulkan presenter ready on {} (matched_guest_gpu={}, dmabuf={})",
            vulkan.device_name, vulkan.matched_guest_gpu, vulkan.supports_dmabuf
        ));

        let mut event_loop: EventLoop<'static, Self> = EventLoop::try_new().map_err(|e| e.to_string())?;
        let loop_handle = event_loop.handle();
        let (release_ping, release_src) = calloop::ping::make_ping().map_err(|e| e.to_string())?;
        let (qemu_ping, qemu_src) = calloop::ping::make_ping().map_err(|e| e.to_string())?;

        // Dup X11 connection fd for calloop epoll.
        let x11_fd = rustix::io::fcntl_dupfd_cloexec(conn.as_fd(), 0).map_err(|e| e.to_string())?;
        let _ = loop_handle.insert_source(
            Generic::new(x11_fd, Interest::READ, Mode::Level),
            |_, _, s: &mut Self| {
                s.drain_x11_events();
                Ok(PostAction::Continue)
            },
        );

        let signals = match signals {
            Some(s) => s,
            None => {
                Signals::new(&[Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP]).map_err(|e| e.to_string())?
            }
        };
        let _ = loop_handle.insert_source(signals, |_, _, s: &mut Self| {
            s.session.running = false;
        });
        let _ = loop_handle.insert_source(activate_rx, |ev, _, s: &mut Self| {
            // X11 has no monitor to name here, so the window fills the one it is on.
            if let calloop::channel::Event::Msg(asked) = ev {
                if asked.showing.fullscreen {
                    s.set_fullscreen(true);
                }
                s.raise_window();
            }
        });
        let _ = loop_handle.insert_source(clipboard_rx, |ev, _, s: &mut Self| {
            if let calloop::channel::Event::Msg(text) = ev
                && let Some(ref mut cw) = s.session.clipboard
                && let Some(text) = cw.on_guest_text(text)
            {
                s.clip.set_clipboard(&s.conn, s.window, &s.atoms, text);
            }
        });
        let _ = loop_handle.insert_source(files_rx, |ev, _, s: &mut Self| {
            if let calloop::channel::Event::Msg(fe) = ev {
                match fe {
                    FileEvent::Toast(msg) => {
                        s.session.bar.show_toast(msg, false, Instant::now());
                        s.overlay_dirty = true;
                    }
                    FileEvent::HoldPointer(held) => s.session.pointer_held = held,
                    FileEvent::PressLeft(down) => s.session.send_button("left", down),
                    FileEvent::TapEscape => s.session.tap_key(crate::session::files_worker::ESCAPE_EVDEV),
                    FileEvent::StirPointer(x, y) => {
                        s.session.send_abs_motion(x, y, s.placement.width, s.placement.height);
                    }
                    FileEvent::StartHostDrag { .. } => {}
                }
            }
        });
        let _ = loop_handle.insert_source(release_src, |_, _, s: &mut Self| {
            if let Some(sock) = s.session.gpu_socket.as_mut() {
                sock.keep_up();
            }
            s.pump_frames();
        });
        let _ = loop_handle.insert_source(qemu_src, |_, _, s: &mut Self| {
            s.pump_frames();
        });
        let _ = loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(250)),
            |_, _, s: &mut Self| {
                s.tick_250ms();
                TimeoutAction::ToDuration(Duration::from_millis(250))
            },
        );
        let _ =
            loop_handle.insert_source(Timer::from_duration(Duration::from_secs(1)), |_, _, s: &mut Self| {
                s.tick_1s();
                TimeoutAction::ToDuration(Duration::from_secs(1))
            });

        let start_fs = session.machine.opens_fullscreen || session.showing.fullscreen;
        let start_max = session.opened.maximized && !start_fs;
        let wants_tiles = !session.memory_frames && vulkan.supports_dmabuf;

        let mut state = Self {
            session,
            conn,
            root,
            window,
            atoms,
            input,
            clip,
            vulkan,
            painter: Painter::new(),
            loop_handle,
            socket_fd_token: None,
            release_ping,
            qemu_ping,
            monitors,
            width: i32::from(init_w),
            height: i32::from(init_h),
            normal_width: i32::from(init_w),
            normal_height: i32::from(init_h),
            fullscreen: false,
            maximized: false,
            placement: Placement { x: 0.0, y: 0.0, width: i32::from(init_w), height: i32::from(init_h) },
            overlay_dirty: true,
            spinner_phase: 0.0,
            rel_rem_x: 0.0,
            rel_rem_y: 0.0,
            pointer_x: 0.0,
            pointer_y: 0.0,
            bar_button_down: false,
            last_slot: None,
            wants_tiles,
        };

        if start_max {
            state.set_maximized(true);
        }
        if start_fs {
            state.set_fullscreen(true);
        }

        state.ensure_sources();
        state.render_now();

        while state.session.running {
            let timeout = if state.session.has_pending_abs() || state.session.has_pending_rel() {
                Some(crate::session::ABS_MIN_INTERVAL)
            } else if !state.session.bar.has_picture {
                Some(Duration::from_millis(60))
            } else {
                Some(Duration::from_millis(250))
            };
            event_loop.dispatch(timeout, &mut state).map_err(|e| e.to_string())?;
            state.drain_x11_events();
            state.session.flush_pending_abs_if_due();
            state.session.flush_pending_rel_if_due();
            if !state.session.bar.has_picture {
                state.spinner_phase = (state.spinner_phase + 0.22) % std::f32::consts::TAU;
                state.overlay_dirty = true;
            }
            let sit = state.session.bar.situation();
            if state.session.bar.bar.tick(sit, Instant::now()) {
                state.overlay_dirty = true;
            }
            state.pump_frames();
            if state.overlay_dirty {
                state.render_now();
            }
        }

        state.input.ungrab_pointer(&state.conn, state.window);
        state.input.set_keyboard_grab(&state.conn, state.window, false);
        state.input.keep_context_alive();
        if !state.fullscreen {
            let _ = size::remember(
                &state.session.context,
                &state.session.machine.id,
                (state.normal_width, state.normal_height),
                state.maximized,
                state.session.opened,
            );
        }
        state.session.shutdown();
        Ok(())
    }

    fn drain_x11_events(&mut self) {
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            self.handle_x11_event(ev);
        }
    }

    fn handle_x11_event(&mut self, ev: XEvent) {
        match ev {
            XEvent::ConfigureNotify(cfg) if cfg.window == self.window => {
                let w = i32::from(cfg.width).max(1);
                let h = i32::from(cfg.height).max(1);
                if w != self.width || h != self.height {
                    self.width = w;
                    self.height = h;
                    if !self.maximized && !self.fullscreen {
                        self.normal_width = w;
                        self.normal_height = h;
                    }
                    self.placement = fit_picture(self.width, self.height, 1.0, self.session.frame_size);
                    let _ = self.vulkan.recreate_swapchain(self.width as u32, self.height as u32);
                    if let Some(ws) = self.session.window_size.as_mut() {
                        let frame =
                            self.session.frame_size.map(|(fw, fh)| (fw.max(1) as u32, fh.max(1) as u32));
                        ws.tick(Some((self.width as u32, self.height as u32)), frame);
                    }
                    self.overlay_dirty = true;
                }
            }
            XEvent::Expose(_) => self.overlay_dirty = true,
            // Ignore synthetic grab/ungrab focus transitions so XGrabKeyboard does not self-trigger
            // a focus feedback loop with IMEs like ibus.
            XEvent::FocusIn(ev) if ev.mode == NotifyMode::NORMAL => {
                self.session.focused = true;
                self.input.set_keyboard_grab(
                    &self.conn,
                    self.window,
                    self.session.should_inhibit_shortcuts(),
                );
                self.clip.request_host_clipboard(&self.conn, self.window, &self.atoms);
            }
            XEvent::FocusOut(ev) if ev.mode == NotifyMode::NORMAL => {
                self.session.focused = false;
                self.session.release_all_input();
                let (next, step) = self.session.capture.dropped();
                self.session.capture = next;
                self.apply_capture(step);
                self.input.set_keyboard_grab(&self.conn, self.window, false);
            }
            XEvent::KeyPress(k) => {
                let evdev = u32::from(k.detail).saturating_sub(8);
                if evdev == 1 {
                    if self.session.bar.confirm_force_off {
                        self.session.bar.confirm_force_off = false;
                        self.overlay_dirty = true;
                        return;
                    }
                    if self.session.bar.menu_open {
                        self.session.bar.menu_open = false;
                        self.overlay_dirty = true;
                        return;
                    }
                }
                if let Some(sc) = self.input.match_shortcut(k.detail, k.state) {
                    self.handle_shortcut(sc);
                    return;
                }
                self.session.send_key(evdev, true);
            }
            XEvent::KeyRelease(k) => {
                let evdev = u32::from(k.detail).saturating_sub(8);
                self.session.send_key(evdev, false);
            }
            XEvent::MotionNotify(m) => {
                let x = f32::from(m.event_x);
                let y = f32::from(m.event_y);
                self.pointer_x = x;
                self.pointer_y = y;
                self.on_pointer_motion(x, y);
            }
            XEvent::LeaveNotify(_) => {
                self.bar_button_down = false;
                self.session.bar.hovered = None;
                self.session.bar.bar.pointer_left(Instant::now());
                self.input.set_override_cursor(&self.conn, self.window, None);
                self.overlay_dirty = true;
            }
            XEvent::ButtonPress(b) => {
                if b.detail == 4 {
                    self.session.send_scroll(-1.0, false);
                    return;
                }
                if b.detail == 5 {
                    self.session.send_scroll(1.0, false);
                    return;
                }
                let (x, y) = (f32::from(b.event_x), f32::from(b.event_y));
                if !self.session.capture.held() && b.detail == 1 {
                    match self.handle_ui_click(x, y, b.root_x, b.root_y) {
                        UiClick::Consumed => {
                            self.bar_button_down = true;
                            return;
                        }
                        UiClick::WmAction => return,
                        UiClick::PassThrough => {}
                    }
                }
                if let Some(name) = x11_button_name(b.detail) {
                    self.session.send_button(name, true);
                }
            }
            XEvent::ButtonRelease(b) => {
                if b.detail == 1 && self.bar_button_down {
                    self.bar_button_down = false;
                    return;
                }
                if let Some(name) = x11_button_name(b.detail) {
                    self.session.send_button(name, false);
                }
            }
            XEvent::XinputRawMotion(raw) if self.session.capture.held() => {
                let (dx, dy) = decode_xi_raw_motion(&raw, &mut self.rel_rem_x, &mut self.rel_rem_y);
                self.session.send_rel_motion(dx, dy);
            }
            XEvent::ClientMessage(msg) => {
                if msg.type_ == self.atoms.wm_protocols
                    && msg.data.as_data32()[0] == self.atoms.wm_delete_window
                {
                    self.session.running = false;
                } else {
                    self.clip.on_xdnd_message(&self.conn, self.window, &msg, &self.atoms);
                }
            }
            XEvent::SelectionClear(sc) => self.clip.on_selection_clear(sc.selection, &self.atoms),
            XEvent::SelectionRequest(sr) => self.clip.on_selection_request(&self.conn, &sr, &self.atoms),
            XEvent::SelectionNotify(sn) => {
                if let Some(ev) = self.clip.on_selection_notify(&self.conn, self.window, &sn, &self.atoms) {
                    self.handle_data_event(ev);
                }
            }
            XEvent::PropertyNotify(pn) => {
                if pn.window == self.window && pn.atom == self.atoms.net_wm_state {
                    self.sync_wm_state();
                } else if let Some(ev) =
                    self.clip.on_property_notify(&self.conn, self.window, &pn, &self.atoms)
                {
                    self.handle_data_event(ev);
                }
            }
            _ => {}
        }
    }

    fn handle_data_event(&mut self, ev: X11DataEvent) {
        match ev {
            X11DataEvent::HostText(text) => {
                if let Some(cw) = self.session.clipboard.as_mut() {
                    cw.host_text(text);
                }
            }
            X11DataEvent::DndDrop(paths) => {
                if let Some(f) = &self.session.files {
                    f.stage_drop(paths);
                    f.finish();
                }
            }
        }
    }

    fn ensure_sources(&mut self) {
        self.session.follow_guest(Some(self.qemu_ping.clone()));
        let rate = self.monitors.first().map(|m| m.millihertz).unwrap_or(60_000);
        if self.session.connect_frame_socket(
            Vec::new(),
            rate,
            0,
            self.wants_tiles,
            false,
            Some(self.release_ping.clone()),
        ) {
            self.register_socket_wake();
        }
    }

    fn register_socket_wake(&mut self) {
        if let Some(tok) = self.socket_fd_token.take() {
            self.loop_handle.remove(tok);
        }
        let raw_fd = self
            .session
            .gpu_socket
            .as_ref()
            .and_then(|s| s.wake_fd())
            .or_else(|| self.session.forwarded_frames.as_ref().and_then(|f| f.wake_fd()))
            .and_then(|fd| rustix::io::fcntl_dupfd_cloexec(fd, 0).ok());
        if let Some(dup) = raw_fd
            && let Ok(tok) = self.loop_handle.insert_source(
                Generic::new(dup, Interest::READ, Mode::Level),
                |_, _, s: &mut Self| {
                    s.pump_frames();
                    Ok(PostAction::Continue)
                },
            )
        {
            self.socket_fd_token = Some(tok);
        }
    }

    fn pump_frames(&mut self) {
        if self.session.qemu_dmabuf_unsupported() {
            self.ensure_sources();
        }
        if let Some(upd) = self.session.take_cursor_update() {
            match upd {
                CursorUpdate::Hidden => self.input.set_cursor_hidden(&self.conn, self.window, true),
                CursorUpdate::Picture(pic) => {
                    if !self.session.capture.held() {
                        self.input.set_cursor_hidden(&self.conn, self.window, false);
                        self.input.apply_guest_cursor(&self.conn, self.window, Some(&pic));
                    }
                }
            }
        }

        let t0 = Instant::now();
        if let Some(slot) = self.session.newest_own_slot().or_else(|| self.session.newest_qemu_slot()) {
            let d = slot.descriptor;
            let fsize = (d.width as i32, d.height as i32);
            if self.session.frame_size != Some(fsize) {
                self.session.frame_size = Some(fsize);
                self.placement = fit_picture(self.width, self.height, 1.0, self.session.frame_size);
            }
            if !self.session.bar.has_picture {
                self.session.bar.has_picture = true;
                self.overlay_dirty = true;
            }
            let slot = self.session.preview_from_slot(slot);
            self.render_slot(Some(slot));
            self.session.frames_shown += 1;
            self.session.bench.record_recv_to_commit(t0.elapsed());
        } else if let Some(cpu) = self.session.newest_qemu_frame() {
            // After a restart the guest's last frame is still held, and it would win over this one.
            self.last_slot = None;
            let fsize = (cpu.width as i32, cpu.height as i32);
            if self.session.frame_size != Some(fsize) {
                self.session.frame_size = Some(fsize);
                self.placement = fit_picture(self.width, self.height, 1.0, self.session.frame_size);
            }
            if !self.session.bar.has_picture {
                self.session.bar.has_picture = true;
                self.overlay_dirty = true;
            }
            self.session.preview.cpu_frame_came(&cpu);
            self.session.last_cpu_frame = Some(cpu);
            self.render_now();
            self.session.frames_shown += 1;
            self.session.bench.record_recv_to_commit(t0.elapsed());
        }
    }

    fn render_now(&mut self) {
        self.render_slot(None);
    }

    fn render_slot(&mut self, incoming: Option<SlotFrame>) {
        self.overlay_dirty = false;
        let overlay = if self.session.bar.any_overlay_visible() {
            self.painter.layout_bar(&mut self.session.bar, self.width as f32);
            self.painter.paint_full_overlay(
                &self.session.bar,
                &self.session.palette,
                self.width as u32,
                self.height as u32,
                1.0,
                self.spinner_phase,
            )
        } else {
            None
        };
        let active = incoming.as_ref().or(self.last_slot.as_ref());
        let cpu = if active.is_none() { self.session.last_cpu_frame.as_ref() } else { None };
        match self.vulkan.present(
            active,
            cpu,
            self.placement,
            self.width as f32,
            self.height as f32,
            overlay.as_ref(),
        ) {
            Ok(()) => {
                if let Some(s) = incoming {
                    self.last_slot = Some(s);
                    if let Some(sock) = self.session.gpu_socket.as_mut() {
                        sock.keep_up();
                    }
                }
            }
            Err(PresentError::OutOfDate) => {
                let _ = self.vulkan.recreate_swapchain(self.width as u32, self.height as u32);
            }
            Err(PresentError::DeviceLost) => {
                let note = gpu_reset::Restart {
                    at: gpu_reset::now(),
                    screen: Some(self.session.machine.id.clone()),
                    fullscreen: self.fullscreen,
                };
                gpu_reset::start_over(&self.session.context, &note, None, &[]);
            }
            Err(PresentError::DmabufUnsupported) => {
                self.last_slot = None;
                if self.session.qemu_uses_dmabuf() {
                    self.session.disable_qemu_dmabuf(
                        "x11 vulkan: QEMU dmabuf import refused; falling back to CPU readback",
                    );
                } else {
                    if self.wants_tiles {
                        self.session
                            .log("x11 vulkan: tiled dmabuf import refused; falling back to linear dmabuf");
                        self.wants_tiles = false;
                    } else if !self.session.memory_frames {
                        self.session
                            .log("x11 vulkan: linear dmabuf import refused; falling back to memory frames");
                        self.session.memory_frames = true;
                    }
                    if let Some(tok) = self.socket_fd_token.take() {
                        self.loop_handle.remove(tok);
                    }
                    self.session.gpu_socket = None;
                }
                self.ensure_sources();
            }
            Err(PresentError::Failed) => {}
        }
    }

    fn tick_250ms(&mut self) {
        if !self.session.check_machine_running() {
            self.session.running = false;
            return;
        }
        if let Some(ws) = self.session.window_size.as_mut() {
            let frame = self.session.frame_size.map(|(fw, fh)| (fw.max(1) as u32, fh.max(1) as u32));
            ws.tick(Some((self.width as u32, self.height as u32)), frame);
        }
        self.ensure_sources();
    }

    fn tick_1s(&mut self) {
        if self.session.bar.expire_toast(Instant::now()) {
            self.overlay_dirty = true;
        }
        if self.session.bar.overlay_on {
            self.session.update_overlay_text();
            self.overlay_dirty = true;
        }
    }
}
