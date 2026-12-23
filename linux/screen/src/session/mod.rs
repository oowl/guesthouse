//! Backend-agnostic guest screen session: input forwarding, capture state, frame routing,
//! window-size negotiation, clipboard/files workers, performance overlay sampler, and thumbnails.

pub mod capture_state;
pub mod clipboard_worker;
pub mod files_worker;
mod picture;
pub mod window_size;

use crate::bar_state::BarState;
use crate::bench::LatencyTracker;
use crate::frames::dbus_frames::DbusFrames;
use crate::frames::forwarded_frames::ForwardedFrames;
use crate::frames::socket_frames::SocketFrames;
use crate::frames::vmm_frames::VmmFrames;
use crate::frames::{CpuFrame, FrameRoute, FrameSource, SlotFrame};
use crate::preview_picture::PreviewPicture;
use crate::theme;
use capture_state::{Capture, Step};
use clipboard_worker::ClipboardWorker;
use files_worker::{FileEvent, FileLink};
use guesthouse_app_core::app_windows::modes::{self, ScreenMark, mark_screen};
use guesthouse_app_core::context::Context;
use guesthouse_app_core::forwarded_input::ForwardedInput;
use guesthouse_app_core::gpu_sample::{SAMPLE_INTERVAL, Sampler};
use guesthouse_app_core::host_sensors::{HostSensors, SensorsPublisher, sensors_file};
use guesthouse_app_core::input::{Guest, INPUT_SOCKET, MOUSE, TABLET, TABLET_RANGE};
use guesthouse_app_core::log::write_log;
use guesthouse_app_core::machine::{Kind, Machine, load as load_machine};
use guesthouse_app_core::overlay;
use guesthouse_app_core::remote_view;
use guesthouse_app_core::screen::Showing;
use guesthouse_app_core::screen::app_request::{AppRequest, ask_app};
use guesthouse_app_core::screen::keys::{CAPTURE_KEYS, FULLSCREEN_KEYS, shortcuts_on_focus};
use guesthouse_app_core::screen::open_mark::OpenMark;
use guesthouse_app_core::screen_gpu::{machine_card, memory_frames};
use guesthouse_app_core::settings::{read_prefs, write_prefs};
use guesthouse_app_core::tasks::{State, launch, slot_of, status as vm_status};
use guesthouse_app_core::vm_args::{CLIPBOARD_SOCKET, FORWARDED_INPUT_SOCKET};
use guesthouse_basics::theme::ThemePalette;
use guesthouse_basics::window_state::SavedWindow;
use guesthouse_frame_socket::Format;
use guesthouse_remote_view_core::wording::only_notice;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use window_size::WindowSize;

const WHEEL_STEPS_MOST: f64 = 30.0;
const WHEEL_STEP_PIXELS: f64 = 15.0;
/// Cap uncaptured QMP tablet `abs` sends to 250 Hz so high-polling mice do not queue stale moves.
pub const ABS_MIN_INTERVAL: Duration = Duration::from_millis(4);
/// Coalesce captured QMP mouse `rel` deltas losslessly to 250 Hz so high-polling mice do not flood QEMU HID.
pub const REL_MIN_INTERVAL: Duration = Duration::from_millis(4);

pub fn abs_flush_due(last_sent: Option<Instant>, now: Instant) -> bool {
    last_sent.is_none_or(|t| now.saturating_duration_since(t) >= ABS_MIN_INTERVAL)
}

pub fn rel_flush_due(last_sent: Option<Instant>, now: Instant) -> bool {
    last_sent.is_none_or(|t| now.saturating_duration_since(t) >= REL_MIN_INTERVAL)
}

/// Translates Linux evdev mouse button code to QEMU QMP button name.
pub fn evdev_button_name(code: u32) -> Option<&'static str> {
    match code {
        0x110 => Some("left"),
        0x111 => Some("right"),
        0x112 => Some("middle"),
        0x113 => Some("side"),
        0x114 => Some("extra"),
        _ => None,
    }
}

/// Translates X11 button number (1..=9) to QEMU QMP button name.
pub fn x11_button_name(button: u8) -> Option<&'static str> {
    match button {
        1 => Some("left"),
        2 => Some("middle"),
        3 => Some("right"),
        8 => Some("side"),
        9 => Some("extra"),
        _ => None,
    }
}

pub fn shortcuts_go_to_guest(focused: bool, on_focus: bool, captured: bool) -> bool {
    focused && (on_focus || captured)
}

pub fn wheel_steps(rest: &mut f64, turned: f64, in_pixels: bool) -> i32 {
    let turned = if in_pixels { turned / WHEEL_STEP_PIXELS } else { turned };
    if !turned.is_finite() {
        return 0;
    }
    let sum = (*rest + turned).clamp(-WHEEL_STEPS_MOST, WHEEL_STEPS_MOST);
    let steps = sum.trunc();
    *rest = sum - steps;
    steps as i32
}

pub struct ScreenSession {
    pub context: Arc<Context>,
    pub machine: Machine,
    pub known: Machine,
    pub opened: SavedWindow,
    /// How this start was asked to show the machine, beyond what the machine's settings say.
    pub showing: Showing,
    pub _open_mark: Option<OpenMark>,
    pub _screen_mark: Option<ScreenMark>,
    pub run_folder: PathBuf,
    pub route: FrameRoute,
    /// The guest's own frames haven't come since it started or restarted. See `picture.rs`.
    pub booting: bool,
    pub direct_frames: bool,
    pub memory_frames: bool,
    pub tiles_failed: bool,
    pub tiles_offered: bool,
    pub memory_offered: bool,
    pub sync_allowed: bool,
    pub qemu_dmabuf_allowed: bool,
    pub qemu_dmabuf_fallback_size: Option<(u32, u32)>,
    pub guest_card_pci: String,
    pub gpu_socket: Option<SocketFrames>,
    pub forwarded_frames: Option<ForwardedFrames>,
    pub qemu_display: Option<DbusFrames>,
    /// What QEMU's display is to it, for a VM on the native backend.
    pub vmm_display: Option<VmmFrames>,
    pub guest_input: Option<Guest>,
    pub guest_tablet_primed: bool,
    pub forwarded_input: Option<ForwardedInput>,
    pub keys_down: BTreeSet<u32>,
    pub buttons_down: BTreeSet<&'static str>,
    pub last_pointer: Option<(i64, i64)>,
    pub pending_abs: Option<(i64, i64)>,
    pub last_abs_sent: Option<Instant>,
    pub pending_rel: (i64, i64),
    pub last_rel_sent: Option<Instant>,
    pub pointer_held: bool,
    pub pointer_missed: Option<(f64, f64)>,
    pub wheel_rest: f64,
    pub capture: Capture,
    pub focused: bool,
    pub frame_size: Option<(i32, i32)>,
    pub frames_shown: u64,
    pub overlay_publisher: Option<SensorsPublisher>,
    pub overlay_sampler: Option<Sampler>,
    pub overlay_last: (u64, Instant),
    pub window_size: Option<WindowSize>,
    pub clipboard: Option<ClipboardWorker>,
    pub clipboard_tx: calloop::channel::Sender<String>,
    pub files: Option<Arc<FileLink>>,
    pub bar: BarState,
    pub palette: ThemePalette,
    pub bench: LatencyTracker,
    pub last_cpu_frame: Option<CpuFrame>,
    pub preview: PreviewPicture,
    pub running: bool,
    pub remote_view_checked: Instant,
    pub settings_checked: Instant,
    pub button_layout: Option<String>,
}

impl ScreenSession {
    pub fn new(
        context: Arc<Context>,
        machine: Machine,
        opened: SavedWindow,
        open_mark: Option<OpenMark>,
        button_layout: Option<String>,
        clipboard_tx: calloop::channel::Sender<String>,
        files_tx: calloop::channel::Sender<FileEvent>,
    ) -> Self {
        let prefs = read_prefs(&context);
        let palette = theme::palette_from_prefs(&prefs);
        let slot = slot_of(&context, &machine);
        let run_folder = context.run_folder(slot);
        let screen_mark = slot.and_then(|s| mark_screen(&context, s).ok().flatten());
        // If app windows are running for this machine, stop the viewer and restore the guest
        // desktop before the full screen connects to `frames.sock` and `input.sock`.
        if let Some(s) = slot {
            let ending = modes::Ending {
                proc: std::path::Path::new("/proc"),
                terminate: &modes::terminate,
                wait: modes::END_WAIT,
            };
            if let Err(err) = modes::free_for_screen(&context, &machine, s, &ending) {
                let _ = write_log(&context, &format!("screen: {}", err.0));
            }
        }
        let route = FrameRoute::of(&machine);
        let direct_frames = machine.direct_frames();
        let guest_card_pci = machine_card(&context, &machine);
        let preview = PreviewPicture::new(context.clone(), machine.clone(), guest_card_pci.clone());
        let mem = machine.has_gpu() && memory_frames(&context, &machine);
        let buttons = theme::pill_buttons(button_layout.as_deref(), false);
        let mut bar = BarState::new(machine.name.clone(), machine.overlay, machine.bar_hides(), buttons);
        bar.hint = format!("{CAPTURE_KEYS} captures mouse · {FULLSCREEN_KEYS} fullscreen");
        let (overlay_publisher, overlay_sampler) = if machine.overlay {
            let (publisher, sampler) = start_overlay(&context, &machine);
            (publisher, Some(sampler))
        } else {
            (None, None)
        };
        let window_size = machine
            .sizes_to_window()
            .then(|| WindowSize::new(context.clone(), machine.clone(), slot))
            .flatten();
        let clipboard = start_clipboard(&context, &machine, slot, &run_folder, clipboard_tx.clone());
        let files = if machine.kind == Kind::Windows {
            Some(FileLink::new(context.clone(), machine.clone(), slot, files_tx))
        } else {
            None
        };
        let known = machine.clone();
        Self {
            context,
            machine,
            known,
            opened,
            showing: Showing::default(),
            _open_mark: open_mark,
            _screen_mark: screen_mark,
            run_folder,
            route,
            booting: true,
            direct_frames,
            memory_frames: mem,
            tiles_failed: false,
            tiles_offered: false,
            memory_offered: mem,
            sync_allowed: true,
            qemu_dmabuf_allowed: !mem,
            qemu_dmabuf_fallback_size: None,
            guest_card_pci,
            gpu_socket: None,
            forwarded_frames: None,
            qemu_display: None,
            vmm_display: None,
            guest_input: None,
            guest_tablet_primed: false,
            forwarded_input: None,
            keys_down: BTreeSet::new(),
            buttons_down: BTreeSet::new(),
            last_pointer: None,
            pending_abs: None,
            last_abs_sent: None,
            pending_rel: (0, 0),
            last_rel_sent: None,
            pointer_held: false,
            pointer_missed: None,
            wheel_rest: 0.0,
            capture: Capture::Off,
            focused: false,
            frame_size: None,
            frames_shown: 0,
            overlay_publisher,
            overlay_sampler,
            overlay_last: (0, Instant::now()),
            window_size,
            clipboard,
            clipboard_tx,
            files,
            bar,
            palette,
            bench: LatencyTracker::default(),
            last_cpu_frame: None,
            preview,
            running: true,
            remote_view_checked: Instant::now(),
            settings_checked: Instant::now(),
            button_layout,
        }
    }

    pub fn log(&self, text: &str) {
        let _ = write_log(&self.context, text);
    }

    pub fn remember_pref(&self, fields: Value) {
        if let Value::Object(map) = fields {
            let _ = write_prefs(&self.context, map);
        }
    }

    pub fn save_machine(&mut self) {
        match self.machine.save_changes(&self.context, &self.known) {
            Ok(saved) => {
                self.known = saved.clone();
                self.machine = saved;
            }
            Err(err) => {
                self.log(&format!("screen: {}", err.0));
                self.bar.show_toast(err.0, true, Instant::now());
            }
        }
    }

    pub fn shortcuts_on_focus(&self) -> bool {
        shortcuts_on_focus(&read_prefs(&self.context))
    }

    pub fn should_inhibit_shortcuts(&self) -> bool {
        shortcuts_go_to_guest(self.focused, self.shortcuts_on_focus(), self.capture.held())
    }

    /// Connects or checks guest QMP input, forwarded input, and QEMU D-Bus display.
    pub fn follow_guest(&mut self, qemu_wake: Option<calloop::ping::Ping>) {
        if self.guest_input.as_ref().is_some_and(|g| !g.alive()) {
            self.guest_input = None;
            self.guest_tablet_primed = false;
            self.guest_restarted();
        }
        if self.guest_input.as_ref().is_some_and(|g| g.take_resets() > 0) {
            self.guest_restarted();
        }
        if self.guest_input.is_none()
            && let Ok(guest) = Guest::connect(&self.run_folder.join(INPUT_SOCKET))
        {
            self.guest_input = Some(guest);
            self.guest_tablet_primed = false;
        }
        if !self.guest_tablet_primed
            && !self.capture.held()
            && let Some(guest) = self.guest_input.as_mut()
            && guest.knows_mice()
        {
            guest.point_with(TABLET);
            guest.flush();
            self.guest_tablet_primed = true;
        }
        if self.route == FrameRoute::Forwarded {
            if self.forwarded_input.as_ref().is_some_and(|f| !f.alive()) {
                self.forwarded_input = None;
            }
            if self.forwarded_input.is_none()
                && let Ok(input) = ForwardedInput::connect(&self.run_folder.join(FORWARDED_INPUT_SOCKET))
            {
                self.forwarded_input = Some(input);
            }
            if self.forwarded_frames.as_ref().is_some_and(|f| !f.alive()) {
                self.forwarded_frames = None;
            }
            if self.forwarded_frames.is_none()
                && let Ok(src) = ForwardedFrames::connect(&self.run_folder)
            {
                self.forwarded_frames = Some(src);
            }
        }
        self.follow_qemu(qemu_wake);
    }

    /// Attempts to connect `SocketFrames` if `route == FrameSocket` and not yet connected.
    /// Returns `true` if a new connection was just established (caller should register its fd on calloop).
    #[allow(clippy::too_many_arguments)]
    pub fn connect_frame_socket(
        &mut self,
        offered_formats: Vec<Format>,
        refresh_millihertz: u32,
        peak_nits: u32,
        wants_tiles: bool,
        wants_sync: bool,
        release_wake: Option<calloop::ping::Ping>,
    ) -> bool {
        if self.route != FrameRoute::FrameSocket {
            return false;
        }
        if self.gpu_socket.as_ref().is_some_and(|s| !s.alive()) {
            if self.gpu_socket.as_ref().is_some_and(SocketFrames::sync_rejected) {
                self.sync_allowed = false;
                self.log("frames: daemon does not support explicit sync; reconnecting with implicit sync");
            }
            self.gpu_socket = None;
        }
        if self.gpu_socket.is_some() {
            return false;
        }
        let ask_sync = wants_sync && self.sync_allowed;
        match SocketFrames::connect(
            &self.run_folder,
            offered_formats,
            refresh_millihertz,
            peak_nits,
            self.memory_frames,
            wants_tiles,
            ask_sync,
            release_wake,
        ) {
            Ok(sock) => {
                self.tiles_offered = wants_tiles;
                self.memory_offered = self.memory_frames;
                let mode = if self.memory_frames {
                    "in memory"
                } else if wants_tiles {
                    "with the card's tiles on offer"
                } else {
                    "in rows only"
                };
                self.log(&format!("frames: connected to the daemon, {mode}"));
                self.gpu_socket = Some(sock);
                true
            }
            Err(_) => false,
        }
    }

    /// Polls machine status; returns `false` if the VM has stopped and the screen should close.
    pub fn check_machine_running(&mut self) -> bool {
        let status = vm_status(&self.context, &self.machine);
        if self.settings_checked.elapsed() >= Duration::from_secs(1) {
            self.settings_checked = Instant::now();
            if let Ok(fresh) = load_machine(&self.context, &self.machine.id) {
                if fresh.window_size_off != self.machine.window_size_off {
                    self.machine.window_size_off = fresh.window_size_off;
                    self.known.window_size_off = fresh.window_size_off;
                    if self.machine.sizes_to_window() {
                        if self.window_size.is_none() {
                            let slot = slot_of(&self.context, &self.machine);
                            self.window_size =
                                WindowSize::new(self.context.clone(), self.machine.clone(), slot);
                        }
                    } else {
                        self.window_size = None;
                    }
                }
                if fresh.clipboard != self.machine.clipboard {
                    self.machine.clipboard = fresh.clipboard;
                    self.known.clipboard = fresh.clipboard;
                    let slot = slot_of(&self.context, &self.machine);
                    self.clipboard = start_clipboard(
                        &self.context,
                        &self.machine,
                        slot,
                        &self.run_folder,
                        self.clipboard_tx.clone(),
                    );
                }
            }
        }
        if let Some(ws) = self.window_size.as_mut() {
            ws.follow_tasks(&status);
        }
        self.bar.allow_shut_down = !status.busy;
        self.route = FrameRoute::now(&self.machine, &status);
        if self.machine.kind == Kind::Windows && self.remote_view_checked.elapsed() >= Duration::from_secs(2)
        {
            self.remote_view_checked = Instant::now();
            self.bar.remote_notice = remote_view::allowed(&self.context, &self.machine)
                .then(|| remote_view::info(&self.context, &self.machine).viewing_only().map(only_notice))
                .flatten();
        }
        has_screen(status.state)
    }

    /// Immediate, zero-coalescing key forwarding to the guest (evdev keycode).
    pub fn send_key(&mut self, evdev_code: u32, down: bool) {
        let t0 = Instant::now();
        if let Some(fwd) = self.forwarded_input.as_mut() {
            fwd.key(evdev_code, down);
            self.bench.record_input_to_send(t0.elapsed());
            return;
        }
        if let Some(guest) = self.guest_input.as_mut()
            && (down || self.keys_down.contains(&evdev_code))
        {
            guest.key(evdev_code, down);
            guest.flush();
            if down {
                self.keys_down.insert(evdev_code);
            } else {
                self.keys_down.remove(&evdev_code);
            }
            self.bench.record_input_to_send(t0.elapsed());
        }
    }

    /// A held key pressed again, as a keyboard that repeats would. Nothing goes for a key that
    /// was let go in the guest meanwhile.
    pub fn repeat_key(&mut self, evdev_code: u32) {
        if self.forwarded_input.is_some() || self.keys_down.contains(&evdev_code) {
            self.send_key(evdev_code, true);
        }
    }

    pub fn tap_key(&mut self, evdev_code: u32) {
        if let Some(guest) = self.guest_input.as_mut() {
            guest.key(evdev_code, true);
            guest.key(evdev_code, false);
            guest.flush();
        }
    }

    /// Coalesced absolute pointer motion in picture-local coordinates (max 250 Hz to QEMU tablet,
    /// flushed immediately before buttons/scroll so clicks always land on the exact pixel).
    pub fn send_abs_motion(&mut self, x: f64, y: f64, pic_w: i32, pic_h: i32) {
        if self.capture.held() {
            return;
        }
        if self.pointer_held {
            self.pointer_missed = Some((x, y));
            return;
        }
        if let Some(fwd) = self.forwarded_input.as_mut() {
            let t0 = Instant::now();
            let (fw, fh) = self.frame_size.unwrap_or((pic_w, pic_h));
            let gx = x * f64::from(fw) / f64::from(pic_w.max(1));
            let gy = y * f64::from(fh) / f64::from(pic_h.max(1));
            fwd.move_to(gx, gy);
            self.bench.record_input_to_send(t0.elapsed());
            return;
        }
        let scaled = |val: f64, size: i32| {
            ((val * TABLET_RANGE as f64 / f64::from(size.max(1))) as i64).clamp(0, TABLET_RANGE)
        };
        let pos = (scaled(x, pic_w), scaled(y, pic_h));
        if self.pending_abs == Some(pos) || (self.pending_abs.is_none() && self.last_pointer == Some(pos)) {
            return;
        }
        self.pending_abs = Some(pos);
        self.flush_pending_abs_if_due();
    }

    pub fn has_pending_abs(&self) -> bool {
        self.pending_abs.is_some()
    }

    pub fn flush_pending_abs_if_due(&mut self) {
        if self.pending_abs.is_some() && abs_flush_due(self.last_abs_sent, Instant::now()) {
            self.flush_pending_abs_now();
        }
    }

    pub fn flush_pending_abs_now(&mut self) {
        let Some(pos) = self.pending_abs else { return };
        let Some(guest) = self.guest_input.as_mut() else {
            return;
        };
        if !guest.knows_mice() {
            return;
        }
        self.pending_abs = None;
        if !self.guest_tablet_primed && !self.capture.held() {
            guest.point_with(TABLET);
            self.guest_tablet_primed = true;
        }
        if self.last_pointer != Some(pos) {
            let t0 = Instant::now();
            self.last_pointer = Some(pos);
            self.last_abs_sent = Some(t0);
            guest.move_to(pos.0, pos.1);
            guest.flush();
            self.bench.record_input_to_send(t0.elapsed());
        }
    }

    /// Losslessly coalesced relative pointer motion when captured (max 250 Hz to QEMU USB mouse,
    /// flushed immediately before buttons/scroll so clicks land cleanly without QMP queue flooding).
    pub fn send_rel_motion(&mut self, dx: i64, dy: i64) {
        if !self.capture.held() || (dx == 0 && dy == 0) {
            return;
        }
        self.pending_rel.0 = self.pending_rel.0.saturating_add(dx);
        self.pending_rel.1 = self.pending_rel.1.saturating_add(dy);
        self.flush_pending_rel_if_due();
    }

    pub fn has_pending_rel(&self) -> bool {
        self.pending_rel != (0, 0)
    }

    pub fn flush_pending_rel_if_due(&mut self) {
        if self.pending_rel != (0, 0) && rel_flush_due(self.last_rel_sent, Instant::now()) {
            self.flush_pending_rel_now();
        }
    }

    pub fn flush_pending_rel_now(&mut self) {
        let (dx, dy) = std::mem::take(&mut self.pending_rel);
        if (dx != 0 || dy != 0)
            && self.capture.held()
            && let Some(guest) = self.guest_input.as_mut()
        {
            let t0 = Instant::now();
            self.last_rel_sent = Some(t0);
            guest.nudge(dx, dy);
            self.bench.record_input_to_send(t0.elapsed());
        }
    }

    pub fn send_button(&mut self, name: &'static str, down: bool) {
        if self.capture.held() {
            self.flush_pending_rel_now();
        } else {
            self.flush_pending_abs_now();
        }
        let t0 = Instant::now();
        if let Some(fwd) = self.forwarded_input.as_mut() {
            fwd.button(name, down);
            self.bench.record_input_to_send(t0.elapsed());
            return;
        }
        if let Some(guest) = self.guest_input.as_mut() {
            guest.button(name, down);
            guest.flush();
            if down {
                self.buttons_down.insert(name);
            } else {
                self.buttons_down.remove(name);
            }
            self.bench.record_input_to_send(t0.elapsed());
        }
    }

    pub fn send_scroll(&mut self, delta: f64, in_pixels: bool) {
        if self.capture.held() {
            self.flush_pending_rel_now();
        } else {
            self.flush_pending_abs_now();
        }
        let steps = wheel_steps(&mut self.wheel_rest, delta, in_pixels);
        if steps == 0 {
            return;
        }
        if let Some(fwd) = self.forwarded_input.as_mut() {
            fwd.scroll(steps);
            return;
        }
        if let Some(guest) = self.guest_input.as_mut() {
            let name = if steps > 0 { "wheel-down" } else { "wheel-up" };
            for _ in 0..steps.unsigned_abs() {
                guest.button(name, true);
                guest.button(name, false);
            }
            guest.flush();
        }
    }

    pub fn release_all_input(&mut self) {
        if let Some(guest) = self.guest_input.as_mut() {
            for &code in &self.keys_down {
                guest.key(code, false);
            }
            for &btn in &self.buttons_down {
                guest.button(btn, false);
            }
            guest.flush();
        }
        self.keys_down.clear();
        self.buttons_down.clear();
    }

    pub fn apply_capture_step(&mut self, step: Step) {
        match step {
            Step::Enter => {
                self.pending_abs = None;
                self.pending_rel = (0, 0);
                self.last_rel_sent = None;
                if let Some(guest) = self.guest_input.as_mut() {
                    guest.point_with(MOUSE);
                }
                self.bar.captured = true;
                self.bar.hint = format!("Mouse captured · {CAPTURE_KEYS} releases");
            }
            Step::Leave { had_mouse } => {
                self.pending_rel = (0, 0);
                self.last_rel_sent = None;
                if had_mouse && let Some(guest) = self.guest_input.as_mut() {
                    guest.point_with(TABLET);
                }
                self.bar.captured = false;
                self.bar.hint = format!("{CAPTURE_KEYS} captures mouse · {FULLSCREEN_KEYS} fullscreen");
            }
            Step::Ask | Step::Nothing => {}
        }
    }

    pub fn toggle_overlay(&mut self) {
        self.machine.overlay = !self.machine.overlay;
        self.bar.overlay_on = self.machine.overlay;
        if self.machine.overlay {
            let (publisher, sampler) = start_overlay(&self.context, &self.machine);
            self.overlay_publisher = publisher;
            self.overlay_sampler = Some(sampler);
            self.overlay_last = (self.frames_shown, Instant::now());
            self.update_overlay_text();
        } else {
            self.overlay_sampler = None;
            self.overlay_publisher = None;
            self.bar.overlay_text.clear();
        }
        self.save_machine();
    }

    pub fn update_overlay_text(&mut self) {
        let Some(sampler) = &self.overlay_sampler else { return };
        let (prev_frames, since) = self.overlay_last;
        let sample = sampler.latest();
        let seconds = since.elapsed().as_secs_f64();
        let nits = self.gpu_socket.as_ref().and_then(|s| s.sdr_white_nits());
        self.bar.overlay_text = overlay::text(
            self.frames_shown.saturating_sub(prev_frames) as u32,
            seconds,
            sample.as_ref(),
            sampler.now(),
            nits,
        );
        self.overlay_last = (self.frames_shown, Instant::now());
    }

    pub fn toggle_bar_hides(&mut self) {
        self.machine.bar_stays = !self.machine.bar_stays;
        self.bar.kept = !self.machine.bar_hides();
        self.save_machine();
    }

    pub fn ask_app(&mut self, req: &AppRequest, token: Option<&str>) {
        if let Err(err) = ask_app(&self.context, req, token) {
            self.log(&format!("screen: {}", err.0));
            self.bar.show_toast(err.0, true, Instant::now());
        }
    }

    pub fn launch_task(&mut self, action: &str) {
        match launch(&self.context, action, &self.machine, &[], None) {
            Ok(mut child) => {
                thread::spawn(move || child.wait());
            }
            Err(err) => {
                self.log(&format!("screen: {}", err.0));
                self.bar.show_toast(err.0, true, Instant::now());
            }
        }
    }

    pub fn remember_screen_hdr(&self, answer: guesthouse_app_core::display::ScreenHdr) {
        self.remember_pref(json!({ guesthouse_app_core::display::SCREEN_HDR_PREF: answer.word() }));
    }

    /// Has the preview picture taken from a frame that is about to be shown, if one is due.
    pub fn preview_from_slot(&mut self, slot: SlotFrame) -> SlotFrame {
        let sdr_white_nits = self.gpu_socket.as_ref().and_then(FrameSource::sdr_white_nits);
        self.preview.slot_came(slot, sdr_white_nits)
    }

    pub fn shutdown(&mut self) {
        self.release_all_input();
        self.preview.finish(self.last_cpu_frame.as_ref());
        if let Some(files) = self.files.take() {
            files.stop();
        }
        self.log(&self.bench.summary());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_steps_accumulate_fractional_scroll() {
        let mut rest = 0.0;
        assert_eq!(wheel_steps(&mut rest, 1.0, false), 1);
        assert_eq!(wheel_steps(&mut rest, -1.0, false), -1);
        let steps: i32 = (0..8).map(|_| wheel_steps(&mut rest, 0.125, false)).sum();
        assert_eq!(steps, 1);
        assert_eq!(wheel_steps(&mut rest, 30.0, true), 2);
        assert_eq!(wheel_steps(&mut rest, f64::NAN, false), 0);
    }

    #[test]
    fn thumb_buttons_map_to_side_and_extra() {
        assert_eq!(evdev_button_name(0x110), Some("left"));
        assert_eq!(evdev_button_name(0x113), Some("side"));
        assert_eq!(evdev_button_name(0x114), Some("extra"));
        assert_eq!(x11_button_name(8), Some("side"));
        assert_eq!(x11_button_name(9), Some("extra"));
    }

    #[test]
    fn shortcuts_follow_focus_and_capture() {
        assert!(shortcuts_go_to_guest(true, true, false));
        assert!(!shortcuts_go_to_guest(true, false, false));
        assert!(shortcuts_go_to_guest(true, false, true));
        assert!(!shortcuts_go_to_guest(false, true, true));
    }

    #[test]
    fn abs_coalescing_paces_high_polling_mice() {
        let t0 = Instant::now();
        assert!(abs_flush_due(None, t0));
        assert!(!abs_flush_due(Some(t0), t0 + Duration::from_millis(1)));
        assert!(!abs_flush_due(Some(t0), t0 + Duration::from_millis(3)));
        assert!(abs_flush_due(Some(t0), t0 + ABS_MIN_INTERVAL));
        assert!(rel_flush_due(None, t0));
        assert!(!rel_flush_due(Some(t0), t0 + Duration::from_millis(2)));
        assert!(rel_flush_due(Some(t0), t0 + REL_MIN_INTERVAL));
    }
}

fn start_clipboard(
    context: &Arc<Context>,
    machine: &Machine,
    slot: Option<guesthouse_daemon::slot::Slot>,
    run_folder: &std::path::Path,
    clipboard_tx: calloop::channel::Sender<String>,
) -> Option<ClipboardWorker> {
    if !machine.clipboard || machine.android() || machine.macos() {
        return None;
    }
    if machine.kind == Kind::Windows {
        Some(ClipboardWorker::start(context.clone(), machine.clone(), slot, clipboard_tx))
    } else {
        Some(ClipboardWorker::start_socket(run_folder.join(CLIPBOARD_SOCKET), clipboard_tx))
    }
}

/// Whether a machine in this state has a screen to show. An install has one: that is where the
/// guest's own installer is answered. A paused machine keeps its window, with the picture it
/// stopped at. The window closes itself when this turns false.
fn has_screen(state: State) -> bool {
    matches!(state, State::Running | State::Starting | State::Installing | State::Paused)
}

#[cfg(test)]
mod has_screen_tests {
    use super::{State, has_screen};

    #[test]
    fn the_window_stays_open_while_a_machine_installs() {
        assert!(has_screen(State::Installing));
        assert!(has_screen(State::Starting));
        assert!(has_screen(State::Running));
        assert!(has_screen(State::Paused), "a paused machine keeps its window");
        assert!(!has_screen(State::Off));
    }
}

fn start_overlay(context: &Context, machine: &Machine) -> (Option<SensorsPublisher>, Sampler) {
    let publisher = SensorsPublisher::start(context, machine);
    let path = sensors_file(context, machine);
    let sampler = Sampler::start(Box::new(move || HostSensors::open_at(&path)), SAMPLE_INTERVAL);
    (publisher, sampler)
}
