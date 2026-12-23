// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Live screen viewer session: rmframes subscription, dual zero-blit/Metal presentation, and UI state.

use crate::agent_link::{AgentClient, AgentEvents, open_main_app_or_start};
use crate::chord::send_keys_for_kind;
use crate::cursor::GuestCursorGlyph;
use crate::ffi::{
    CFRelease, CFRetain, DispatchQueueT, GHDirectDisplayState, GHScreenCallbacks, GHScreenUIPtr,
    IOSurfaceRef, RMF_HELLO_GPU_SYNC, RmfCursorCallbacks, RmfFrameMsg, RmfSubCallbacks, RmfSubPtr, cstr,
    dispatch_queue_create, dispatch_release, gh_screen_app_terminate, gh_screen_detect_surface_format,
    gh_screen_dispatch_after_secs, gh_screen_dispatch_main_async, gh_screen_prefs_bool, gh_screen_prefs_int,
    gh_screen_prefs_set_bool, gh_screen_prefs_string, gh_screen_presenter_clear,
    gh_screen_presenter_clear_slots, gh_screen_presenter_present_layer, gh_screen_presenter_present_metal,
    gh_screen_presenter_set_cursor_glyph, gh_screen_presenter_set_cursor_state,
    gh_screen_presenter_set_metal_cursor, gh_screen_presenter_set_shared_event, gh_screen_ui_alert,
    gh_screen_ui_create, gh_screen_ui_destroy, gh_screen_ui_direct_display_state,
    gh_screen_ui_enter_fullscreen, gh_screen_ui_query_view_metrics, gh_screen_ui_set_empty,
    gh_screen_ui_set_pointer_note, gh_screen_ui_set_send_keys, gh_screen_ui_set_stats,
    gh_screen_ui_set_title_subtitle, gh_screen_ui_set_viewer_pill, mach_absolute_time, rmf_sub_close,
    rmf_sub_open_cursor, rmf_sub_release, take_libc_string,
};
use crate::input_bridge::{FastInputPath, InputConn, InputState};
mod apps;
mod callbacks;
use crate::pipeline::metal::MetalState;
use crate::pipeline::pacing::{Intervals, Presentations, write_display_jsonl};
use crate::pipeline::{
    CommitLatencyStats, FrameSlotRing, FrameSlotToken, FrameSync, MetalPresentConfig, PendingMetalFrame,
    PresentLatencyStats, PresentRoute, RouteOverride, SurfaceFormat, Timebase, select_present_route_for_mode,
};
use crate::resources::{self, ResourceMonitor};
use crate::sizing::{ScreenPrefs, WantedScreen};
use crate::status::{
    EmptyAction, MachineStatus, ShareStatus, drop_summary, empty_screen, subtitle, system_name,
};
use callbacks::*;
use guesthouse_core::store;
use libc::{c_char, c_double, c_int, c_void};
use std::collections::HashMap;
use std::ffi::CStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct FrameState {
    slots: Vec<IOSurfaceRef>,
    generation: u32,
    format: SurfaceFormat,
    ring: FrameSlotRing,
    recheck_pending: bool,
    sync: FrameSync,
    verify_slots: bool,
    showing: bool,
    picture_size: Option<(i32, i32)>,
    shown_count: u64,
    stats_since: Instant,
    skipped_count: u64,
    received_count: u64,
    most_held: usize,
    commit_latency: CommitLatencyStats,
    present_latency: PresentLatencyStats,
    presentations: Presentations,
    timebase: Timebase,
}

impl Drop for FrameState {
    fn drop(&mut self) {
        for s in self.slots.drain(..) {
            if !s.is_null() {
                unsafe { CFRelease(s) };
            }
        }
    }
}

struct SyncRequest {
    session: Arc<ScreenSession>,
    connection: u64,
    handle: *mut c_void,
}

pub struct ScreenSession {
    media: crate::media::MediaControls,
    machine: store::Machine,
    print_stats: bool,
    present_jsonl: bool,
    intervals: Option<Mutex<Intervals>>,
    resources: Mutex<ResourceMonitor>,
    pid_file: Mutex<Option<PathBuf>>,
    ui: GHScreenUIPtr,
    frames_queue: DispatchQueueT,
    sub: Mutex<usize>,
    frames: Mutex<FrameState>,
    layer_idle: Condvar,
    visible: AtomicBool,
    fullscreen: AtomicBool,
    apps: AtomicBool,
    route_override: RouteOverride,
    metal_cursor_env: bool,
    last_cursor_redraw: Mutex<Instant>,
    // Keep ownership of the displayed GPU slot on one route after switching back.
    use_metal: AtomicBool,
    cells: Mutex<guesthouse_window_cells_core::Model>,
    metal: Arc<(Mutex<MetalState>, Condvar)>,
    ticker_stop: Arc<(Mutex<bool>, Condvar)>,
    present_thread: Mutex<Option<thread::JoinHandle<()>>>,
    ticker_thread: Mutex<Option<thread::JoinHandle<()>>>,
    input: Mutex<InputState>,
    fast_input: FastInputPath,
    agent: Arc<AgentClient>,
    status: Mutex<MachineStatus>,
    share: Mutex<ShareStatus>,
    refused_reason: Mutex<Option<String>>,
    settled: Mutex<Option<(f64, f64, i32, f64)>>,
    size_not_taken: AtomicBool,
    was_alive: AtomicBool,
    did_auto_fullscreen: AtomicBool,
    secs_no_pic: Mutex<u64>,
    stopping: AtomicBool,
}

unsafe impl Send for ScreenSession {}
unsafe impl Sync for ScreenSession {}

impl ScreenSession {
    pub fn start(
        machine: store::Machine,
        pid_file: Option<PathBuf>,
        print_stats: bool,
        present_jsonl: bool,
    ) -> Arc<Self> {
        let measure = print_stats || present_jsonl;
        let route_override =
            RouteOverride::from_env_value(std::env::var("GUESTHOUSE_SCREEN_ROUTE").ok().as_deref());
        let metal_cfg = MetalPresentConfig::from_env_values(
            std::env::var("GUESTHOUSE_SCREEN_DRAWABLES").ok().as_deref(),
            std::env::var("GUESTHOUSE_SCREEN_VSYNC").ok().as_deref(),
            std::env::var("GUESTHOUSE_SCREEN_METAL_CURSOR").ok().as_deref(),
        );
        // Honor explicit `GUESTHOUSE_SCREEN_ROUTE=metal` (e.g. socket-agent / local testsource
        // benchmarks) while keeping automatic selection when unset.
        let force_metal = route_override == RouteOverride::ForceMetal;
        if force_metal && measure {
            eprintln!(
                "guesthouse-screen: Metal route active (drawables={}, vsync={}, metal_cursor={})",
                metal_cfg.drawables,
                u8::from(metal_cfg.vsync),
                u8::from(metal_cfg.metal_cursor),
            );
        }
        let frames_queue =
            unsafe { dispatch_queue_create(cstr("com.ruxn.guesthouse.frames").as_ptr(), std::ptr::null()) };
        let initial_sub = subtitle(MachineStatus::off().title(), None, false);
        let input_conn = machine.qmp.as_deref().map(|p| InputConn::open(PathBuf::from(p)));
        let fast_input = FastInputPath::new(input_conn.as_ref().map(|c| Arc::clone(&c.link)));

        let initial_app = apps::initial(&machine);
        let session = Arc::new_cyclic(|weak| {
            let ui_cb = GHScreenCallbacks {
                ctx: Box::into_raw(Box::new(weak.clone())) as *mut c_void,
                on_mouse_move: Some(cb_mouse_move),
                on_mouse_move_fast: Some(cb_mouse_move_fast),
                on_mouse_button: Some(cb_mouse_button),
                on_mouse_motion: Some(cb_mouse_motion),
                on_scroll: Some(cb_scroll),
                on_key: Some(cb_key),
                on_flags_changed: Some(cb_flags_changed),
                on_key_equivalent: Some(cb_key_equivalent),
                on_capture_keyboard: Some(cb_capture_keyboard),
                on_release_keyboard: Some(cb_release_keyboard),
                on_toggle_pointer: Some(cb_toggle_pointer),
                on_pointer_inside: Some(cb_pointer_inside),
                on_live_resize: Some(cb_live_resize),
                on_fullscreen_changed: Some(cb_fullscreen_changed),
                on_window_key_changed: Some(cb_window_key_changed),
                on_size_settled: Some(cb_size_settled),
                on_drop_files: Some(cb_drop_files),
                on_send_clipboard: Some(cb_send_clipboard),
                on_visible: Some(cb_visible),
                on_release_leaving: Some(cb_release_leaving),
                on_send_keys_index: Some(cb_send_keys_index),
                on_shut_down: Some(cb_shut_down),
                on_resources_visible: Some(cb_resources_visible),
                on_toggle_stats: Some(cb_toggle_stats),
                on_start_machine: Some(cb_start_machine),
                on_continue_machine: Some(cb_continue_machine),
                on_report_problem: Some(cb_report_problem),
                on_open_preferences: None,
                on_capture_device: Some(cb_capture_device),
                on_volume_panel: Some(cb_volume_panel),
                on_output_gain: Some(cb_output_gain),
                on_output_retry: Some(cb_output_retry),
                on_will_terminate: Some(cb_will_terminate),
                app_pins: Some(apps::pins),
            };
            let suite = ScreenPrefs::shared_suite().map(cstr);
            let ui = unsafe {
                gh_screen_ui_create(
                    cstr(&machine.name).as_ptr(),
                    cstr(&initial_sub).as_ptr(),
                    suite.as_ref().map_or(std::ptr::null(), |name| name.as_ptr()),
                    ui_cb,
                    initial_app.is_some(),
                )
            };
            let sk_titles: String = send_keys_for_kind(&machine.kind)
                .into_iter()
                .map(|i| format!("{}  {}", i.title, i.symbols))
                .collect::<Vec<_>>()
                .join("\n");
            unsafe { gh_screen_ui_set_send_keys(ui, cstr(&sk_titles).as_ptr()) };

            let events: Arc<dyn AgentEvents> = Arc::new(SessionAgentEvents { weak: weak.clone() });
            let agent = AgentClient::new(events);

            Self {
                print_stats,
                present_jsonl,
                intervals: measure.then(|| Mutex::new(Intervals::new())),
                resources: Mutex::new(ResourceMonitor::new(&machine)),
                pid_file: Mutex::new(pid_file),
                ui,
                frames_queue,
                sub: Mutex::new(0),
                layer_idle: Condvar::new(),
                visible: AtomicBool::new(false),
                fullscreen: AtomicBool::new(false),
                route_override,
                metal_cursor_env: metal_cfg.metal_cursor,
                last_cursor_redraw: Mutex::new(Instant::now()),
                use_metal: AtomicBool::new(initial_app.is_some() || force_metal),
                apps: AtomicBool::new(initial_app.is_some()),
                cells: Mutex::default(),
                frames: Mutex::new(FrameState {
                    slots: Vec::new(),
                    generation: 0,
                    format: SurfaceFormat::SdrBgra8,
                    ring: FrameSlotRing::default(),
                    recheck_pending: false,
                    sync: FrameSync::default(),
                    verify_slots: false,
                    showing: false,
                    picture_size: None,
                    shown_count: 0,
                    stats_since: Instant::now(),
                    skipped_count: 0,
                    received_count: 0,
                    most_held: 0,
                    commit_latency: CommitLatencyStats::default(),
                    present_latency: PresentLatencyStats::default(),
                    presentations: Presentations::new(measure),
                    timebase: Timebase::host(),
                }),
                metal: Arc::new((Mutex::new(MetalState::default()), Condvar::new())),
                ticker_stop: Arc::new((Mutex::new(false), Condvar::new())),
                present_thread: Mutex::new(None),
                ticker_thread: Mutex::new(None),
                input: Mutex::new(InputState {
                    conn: input_conn,
                    cursor_shown: true,
                    last_pointer_xy: (-1.0, -1.0),
                    machine_kind: machine.kind.clone(),
                    machine_name: machine.name.clone(),
                    system_name: system_name(&machine.kind).to_string(),
                    ..Default::default()
                }),
                fast_input,
                media: crate::media::MediaControls::new(&machine.id, ui),
                machine,
                agent,
                status: Mutex::new(MachineStatus::off()),
                share: Mutex::new(ShareStatus::default()),
                refused_reason: Mutex::new(None),
                settled: Mutex::new(None),
                size_not_taken: AtomicBool::new(false),
                was_alive: AtomicBool::new(false),
                did_auto_fullscreen: AtomicBool::new(false),
                secs_no_pic: Mutex::new(0),
                stopping: AtomicBool::new(false),
            }
        });

        apps::start(&session, initial_app);
        session.start_present_thread();
        session.attach_frames();
        session.start_ticker();
        session.refresh_ui();
        session
    }

    fn start_present_thread(self: &Arc<Self>) {
        let me = Arc::clone(self);
        if let Ok(handle) =
            thread::Builder::new().name("guesthouse-screen-present".into()).spawn(move || me.present_loop())
        {
            *self.present_thread.lock().unwrap() = Some(handle);
        }
    }

    /// Nobody can see the machine's window. App windows are other windows, so with them it draws.
    fn covered(&self) -> bool {
        !self.visible.load(Ordering::Acquire) && !self.apps.load(Ordering::Acquire)
    }

    fn present_loop(self: &Arc<Self>) {
        let (lock, cv) = &*self.metal;
        loop {
            let (step, replay) = {
                let mut m = lock.lock().unwrap();
                loop {
                    if m.stop || self.stopping.load(Ordering::Acquire) {
                        return;
                    }
                    if let Some(next) = m.next_frame(self.covered()) {
                        break next;
                    }
                    m = cv.wait(m).unwrap();
                }
            };
            let ctx = Arc::into_raw(Arc::clone(self)) as *mut c_void;
            let mut missing = false;
            let ok = unsafe {
                gh_screen_presenter_present_metal(
                    self.ui,
                    step.token.generation,
                    step.token.slot,
                    step.signal_value,
                    &mut missing,
                    step.host_time,
                    Some(cb_metal_completed),
                    &crate::ffi::GHScreenPresented {
                        stream: step.stream,
                        sequence: step.sequence,
                        notify: cb_metal_presented,
                    },
                    ctx,
                )
            };
            if !ok {
                let rel = lock.lock().unwrap().gpu_slots.finish_gpu_read(step.token);
                if let Some(r) = rel {
                    self.release_slot(r.generation, r.slot);
                }
                unsafe { drop(Arc::from_raw(ctx as *const ScreenSession)) };
            }
            {
                let mut m = lock.lock().unwrap();
                let kept = !ok && !replay && m.keep_undrawn(step, self.covered());
                let done = m.gpu_slots.finish_presenting(step.token, ok);
                if kept {
                    continue;
                }
                for r in done {
                    self.release_slot(r.generation, r.slot);
                }
            }
            if replay {
                continue;
            }
            let mut f = self.frames.lock().unwrap();
            let tb = f.timebase;
            if ok {
                f.commit_latency.record(step.host_time, unsafe { mach_absolute_time() }, tb);
                f.shown_count += 1;
            } else {
                f.skipped_count += 1;
            }
        }
    }

    fn attach_frames(self: &Arc<Self>) {
        if !self.stopping.load(Ordering::Acquire) {
            let ctx = Arc::into_raw(Arc::clone(self)).cast_mut().cast();
            unsafe { crate::ffi::dispatch_async_f(self.frames_queue, ctx, cb_open_frames) };
        }
    }

    // Open and replace subscriptions on the same serial queue as rmframes
    // callbacks. In particular SLOTS cannot race installing the new reader.
    fn open_frames(self: &Arc<Self>) {
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let Some(service) = self.machine.frames.as_deref() else {
            return;
        };
        let sync = self.frames.lock().unwrap().sync.hello_sync();
        self.close_sub();
        let ctx = Arc::as_ptr(self) as *mut c_void;
        let sub_cb = RmfSubCallbacks {
            ctx,
            on_slots: Some(cb_on_slots),
            on_frame: Some(cb_on_frame),
            on_gone: Some(cb_on_gone),
            on_refused: Some(cb_on_refused),
        };
        let cur_cb = RmfCursorCallbacks {
            ctx,
            on_cursor_glyph: Some(cb_on_cursor_glyph),
            on_cursor_state: Some(cb_on_cursor_state),
        };
        let mut err = [0 as c_char; 256];
        let sub = unsafe {
            rmf_sub_open_cursor(
                cstr(service).as_ptr(),
                self.frames_queue,
                sub_cb,
                cur_cb,
                if sync { RMF_HELLO_GPU_SYNC } else { 0 },
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if sub.is_null() {
            self.reset_sync();
            let me = Arc::into_raw(Arc::clone(self)) as *mut c_void;
            unsafe { gh_screen_dispatch_after_secs(1.0, Some(cb_retry_attach), me) };
            return;
        }
        *self.sub.lock().unwrap() = sub as usize;
    }

    fn reset_sync(&self) {
        let mut f = self.frames.lock().unwrap();
        f.sync.reset();
        f.presentations.restart();
        f.verify_slots = false;
        unsafe { gh_screen_presenter_set_shared_event(self.ui, std::ptr::null_mut()) };
    }

    // Called by the one-second ticker after connecting the agent. Plain frames
    // have no signal to trigger a retry and the guest may even be idle.
    fn ask_sync_event(self: &Arc<Self>) {
        let Some(service) = self.machine.frames.as_deref() else { return };
        let connection = {
            let f = self.frames.lock().unwrap();
            if f.sync.imported || f.slots.is_empty() || *self.sub.lock().unwrap() == 0 {
                return;
            }
            f.sync.connection
        };
        let request =
            Box::new(SyncRequest { session: Arc::clone(self), connection, handle: std::ptr::null_mut() });
        self.agent.fetch_frame_sync_event(service, cb_sync_event_fetched, Box::into_raw(request).cast());
    }

    /// A BYE gives the publisher every slot back, including any still being
    /// sampled. Stop taking new frames and drain the plain reader first.
    fn finish_upgrade(self: &Arc<Self>) {
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let mut f = self.frames.lock().unwrap();
        if !f.sync.upgrading {
            return;
        }
        self.detach_layer(&mut f);
        let mut m = self.metal.0.lock().unwrap();
        // Nothing would draw it while covered, and the new reader is sent the newest frame again.
        if self.covered()
            && let Some(old) = m.mailbox.clear_pending()
        {
            self.release_slot(old.generation, old.slot);
        }
        if f.ring.held_count() > 0 || m.mailbox.has_pending() || m.gpu_slots.reading() {
            self.schedule_recheck(&mut f);
            return;
        }
        m.gpu_slots.reset_for_new_generation();
        drop(m);
        f.sync.upgrading = false;
        f.verify_slots = true;
        drop(f);
        self.open_frames();
    }

    fn close_sub(&self) {
        let addr = std::mem::replace(&mut *self.sub.lock().unwrap(), 0);
        if addr != 0 {
            unsafe { rmf_sub_close(addr as RmfSubPtr) };
        }
    }

    fn release_slot(&self, generation: u32, slot: u32) {
        let addr = self.sub.lock().unwrap();
        if *addr != 0 {
            unsafe { rmf_sub_release(*addr as RmfSubPtr, generation, slot) };
        }
    }

    /// On frames_queue, after the replacement transaction has been flushed.
    /// The publisher stops sending at four holds, and a hidden window may
    /// lose its display link. Neither arrivals nor vsync can drive this alone.
    fn reap_layer(&self, f: &mut FrameState) {
        let pending = f.ring.reap(
            Instant::now(),
            |slot| {
                let surface = f.slots[slot as usize];
                !surface.is_null() && unsafe { crate::ffi::IOSurfaceIsInUse(surface) }
            },
            |t, _| {
                self.release_slot(t.generation, t.slot);
            },
        );
        if !pending {
            self.layer_idle.notify_all();
        } else {
            self.schedule_recheck(f);
        }
    }

    fn schedule_recheck(&self, f: &mut FrameState) {
        if !f.recheck_pending {
            f.recheck_pending = true;
            let me = self as *const Self;
            // Keep the session alive until the single outstanding timer runs.
            unsafe {
                Arc::increment_strong_count(me);
                let when = crate::ffi::dispatch_time(0, 1_000_000);
                crate::ffi::dispatch_after_f(when, self.frames_queue, me.cast_mut().cast(), cb_recheck_layer);
            }
        }
    }

    fn detach_layer(&self, f: &mut FrameState) {
        if let Some(waiting) = f.ring.waiting.take() {
            self.release_slot(waiting.generation, waiting.slot);
        }
        if f.ring.shown.is_some() {
            unsafe { gh_screen_presenter_present_layer(self.ui, std::ptr::null_mut(), 0) };
            f.ring.retire(true, Instant::now());
            self.reap_layer(f);
        }
    }

    fn start_ticker(self: &Arc<Self>) {
        let me = Arc::clone(self);
        if let Ok(handle) = thread::Builder::new().name("guesthouse-screen-ticker".into()).spawn(move || {
            let mut tick = 0u64;
            let (stop_lock, stop_cv) = &*me.ticker_stop;
            while !me.stopping.load(Ordering::Acquire) {
                if !me.agent.is_connected() {
                    me.agent.connect_once();
                }
                if me.stopping.load(Ordering::Acquire) {
                    break;
                }
                let paused = me.status.lock().unwrap().state == "paused";
                me.fast_input.set_paused(paused);
                if !paused {
                    let mut inp = me.input.lock().unwrap();
                    inp.sync_clipboard(me.ui, &me.machine.folder, me.machine.clipboard.as_deref());
                    if inp.pointer_taken && !inp.conn.as_ref().is_some_and(|c| c.link.has_mouse()) {
                        inp.give_pointer_back(me.ui);
                        me.fast_input.set_pointer_taken(false);
                    }
                }
                me.media.update_captures(me.ui);
                if tick.is_multiple_of(2) && !me.stopping.load(Ordering::Acquire) {
                    me.ask_sync_event();
                    let fps = me.on_second_tick();
                    if !paused {
                        resources::refresh(&me.resources, me.ui, fps);
                    }
                }
                tick += 1;
                let guard = stop_lock.lock().unwrap();
                if *guard {
                    break;
                }
                let _ = stop_cv.wait_timeout(guard, Duration::from_millis(500));
            }
        }) {
            *self.ticker_thread.lock().unwrap() = Some(handle);
        }
    }

    pub(super) fn sync_metal_cursor(&self) {
        let fs = self.fullscreen.load(Ordering::Acquire);
        let (showing, pic) = {
            let f = self.frames.lock().unwrap();
            (f.showing, f.picture_size)
        };
        let mut inp = self.input.lock().unwrap();
        let active = self.metal_cursor_env
            && (fs || inp.pointer_taken)
            && self.route_override != RouteOverride::ForceLayer;
        inp.fullscreen = fs;
        inp.metal_cursor_active = active;
        unsafe { gh_screen_presenter_set_metal_cursor(self.ui, active) };
        inp.update_cursor(self.ui, showing, pic);
    }

    pub(super) fn request_cursor_redraw(&self) {
        let mut last = self.last_cursor_redraw.lock().unwrap();
        // Coalesce pure cursor-only redraws with pending video frames and cap at ~240 Hz
        // so cursor motion never bloats presentations above display refresh.
        if last.elapsed() < Duration::from_millis(4) {
            return;
        }
        let mut m = self.metal.0.lock().unwrap();
        if m.mailbox.has_pending() || m.gpu_slots.shown.is_none() {
            return;
        }
        *last = Instant::now();
        m.redraw = true;
        self.metal.1.notify_one();
    }

    fn on_second_tick(&self) -> c_int {
        let (line, dd_line, dd_state, present_snap, tb, stats_text, show_stats, empty_due, fps) = {
            let mut f = self.frames.lock().unwrap();
            let held_metal = self.metal.0.lock().unwrap().gpu_slots.held_count();
            let held_now = f.ring.held_count() + held_metal;
            let stats = (f.shown_count, f.skipped_count, f.received_count, f.most_held.max(held_now));
            let latency = f.commit_latency.take_summary();
            let present_snap = f.present_latency.take_snapshot();
            let present = present_snap.as_ref().map(|s| s.summary());
            let size = f.picture_size;
            let showing = f.showing;
            let tb = f.timebase;
            f.shown_count = 0;
            f.skipped_count = 0;
            f.received_count = 0;
            f.most_held = held_now;

            let (pw, ph) = size.map_or((0, 0), |(w, h)| (w.max(0) as u32, h.max(0) as u32));
            let mut dd = GHDirectDisplayState::default();
            unsafe { gh_screen_ui_direct_display_state(self.ui, pw, ph, &mut dd) };

            let line = if self.print_stats {
                let sz = size.map_or_else(|| "none".to_string(), |(w, h)| format!("{w}x{h}"));
                let st = if showing { "showing" } else { "waiting" };
                let l_str = latency.map_or_else(String::new, |s| format!(" {s}"));
                let p_str = present.map_or_else(String::new, |s| format!(" {s}"));
                Some(format!(
                    "screen {}: size {} received {} shown {} skipped {} most held {} state {}{}{}",
                    self.machine.name, sz, stats.2, stats.0, stats.1, stats.3, st, l_str, p_str
                ))
            } else {
                None
            };
            let dd_line = if self.print_stats {
                Some(format!(
                    "direct_display ready={} fullscreen={} metal={} opaque={} edr={} scale_1to1={} overlays={} drawables={} vsync={} metal_cursor={}",
                    u8::from(dd.ready),
                    u8::from(dd.fullscreen),
                    u8::from(dd.metal_active),
                    u8::from(dd.opaque),
                    u8::from(dd.edr_active),
                    u8::from(dd.scale_1to1),
                    dd.visible_overlays,
                    dd.drawables,
                    u8::from(dd.vsync),
                    u8::from(dd.metal_cursor),
                ))
            } else {
                None
            };
            let mut st_txt = format!("{} frames a second", stats.0);
            if stats.1 > 0 {
                st_txt.push_str(&format!("\n{} skipped a second", stats.1));
            }
            if let Some((w, h)) = size {
                st_txt.push_str(&format!("\n{w} × {h}"));
            } else {
                st_txt.push_str("\nNo picture");
            }
            let suite = ScreenPrefs::shared_suite().map(cstr);
            let sp = suite.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
            let show_stats =
                unsafe { gh_screen_prefs_bool(sp, cstr(ScreenPrefs::SHOW_STATISTICS_KEY).as_ptr(), false) };
            let mut secs = self.secs_no_pic.lock().unwrap();
            if showing {
                *secs = 0;
            } else {
                *secs += 1;
            }
            let now = Instant::now();
            let elapsed = now.duration_since(f.stats_since).as_secs_f64();
            f.stats_since = now;
            let fps = if showing && elapsed > 0.0 { (stats.0 as f64 / elapsed).round() as c_int } else { -1 };
            (line, dd_line, dd, present_snap, tb, st_txt, show_stats, !showing, fps)
        };
        if let Some(l) = line {
            self.print_stat(&l);
        }
        if let Some(dl) = dd_line {
            self.print_stat(&dl);
        }
        self.report_intervals();
        if self.present_jsonl {
            let now_ticks = unsafe { mach_absolute_time() };
            let t_mono_ns = if tb.denom > 0 {
                ((u128::from(now_ticks) * u128::from(tb.numer)) / u128::from(tb.denom)) as u64
            } else {
                0
            };
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            if let Err(error) = write_display_jsonl(
                &mut out,
                t_mono_ns,
                std::process::id(),
                dd_state.ready,
                dd_state.fullscreen,
                dd_state.metal_active,
                dd_state.opaque,
                dd_state.edr_active,
                dd_state.scale_1to1,
                dd_state.visible_overlays,
                dd_state.drawables,
                dd_state.vsync,
                dd_state.metal_cursor,
                present_snap,
            ) {
                eprintln!("guesthouse-screen: writing direct display state: {error}");
            }
        }
        unsafe { gh_screen_ui_set_stats(self.ui, show_stats, cstr(&stats_text).as_ptr()) };
        if empty_due {
            self.refresh_ui();
        }
        fps
    }

    fn print_stat(&self, line: &str) {
        if self.present_jsonl {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }

    fn report_intervals(&self) {
        let Some(intervals) = &self.intervals else { return };
        // The overlay can request a tick too. Keep the two batches in order,
        // with only the buffer exchange under the presentation lock.
        let mut intervals = intervals.lock().unwrap();
        intervals.swap(&mut self.frames.lock().unwrap().presentations);
        let mut out = self.present_jsonl.then(|| std::io::BufWriter::new(std::io::stdout().lock()));
        match intervals.report(std::process::id(), out.as_mut()) {
            Ok(Some(line)) if self.print_stats => self.print_stat(&line),
            Err(error) => eprintln!("guesthouse-screen: writing presentation intervals: {error}"),
            _ => {}
        }
    }

    fn refresh_ui(&self) {
        let st = self.status.lock().unwrap().clone();
        let sh = self.share.lock().unwrap().clone();
        let refused = self.refused_reason.lock().unwrap().clone();
        let showing = self.frames.lock().unwrap().showing;
        let secs = *self.secs_no_pic.lock().unwrap();
        let settled = *self.settled.lock().unwrap();
        let not_taken = self.size_not_taken.load(Ordering::Relaxed);

        let sub = subtitle(st.title(), settled.map(|(w, h, _, _)| (w as i32, h as i32)), not_taken);
        unsafe {
            gh_screen_ui_set_title_subtitle(self.ui, cstr(&self.machine.name).as_ptr(), cstr(&sub).as_ptr())
        };

        let emp = empty_screen(&self.machine.name, &st, refused.as_deref(), secs);
        let act = match emp.action {
            Some(EmptyAction::Start) => 1,
            Some(EmptyAction::ReportProblem) => 2,
            Some(EmptyAction::Continue) => 3,
            None => 0,
        };
        let enabled = match emp.action {
            Some(EmptyAction::Start) => {
                self.machine.startable
                    && self.agent.is_connected()
                    && matches!(st.state.as_str(), "off" | "failed")
            }
            Some(EmptyAction::ReportProblem) => true,
            Some(EmptyAction::Continue) => self.agent.is_connected(),
            None => false,
        };
        unsafe {
            gh_screen_ui_set_empty(
                self.ui,
                !showing || st.state == "paused",
                cstr(&emp.message).as_ptr(),
                act,
                enabled,
            )
        };

        if sh.state == "listening"
            && let Some(viewer) = sh.viewer.as_deref()
        {
            let msg = format!("{viewer} is viewing");
            unsafe { gh_screen_ui_set_viewer_pill(self.ui, cstr(&msg).as_ptr()) };
        } else {
            unsafe { gh_screen_ui_set_viewer_pill(self.ui, std::ptr::null()) };
        }
        let mut input = self.input.lock().unwrap();
        self.fast_input.set_paused(st.state == "paused");
        if st.state == "paused" {
            input.handle_release(self.ui, false);
            self.fast_input.set_pointer_taken(false);
        }
        input.sync_toolbar(self.ui, st.state == "running", self.machine.sound);
    }

    fn send_wanted_screen(self: &Arc<Self>, wanted: WantedScreen) {
        let id = self.machine.id.clone();
        let me = Arc::clone(self);
        thread::spawn(move || {
            let core_w = guesthouse_core::screen_size::Wanted {
                width_px: wanted.pixels_width as u32,
                height_px: wanted.pixels_height as u32,
                scaling_percent: wanted.scaling_percent as u32,
                refresh_hz: guesthouse_core::screen_size::clamp_refresh_hz(wanted.refresh_hz as u32),
            };
            let _ = guesthouse_core::screen_size::record(&id, core_w);
            // Sent, and once taken kept as the size the machine starts in next time.
            let not_taken = match store::default_folder().and_then(|m| store::find(&m, &id).ok()) {
                Some(m) => guesthouse_core::screen_size::tell(&m, core_w).is_err(),
                None => false,
            };
            me.size_not_taken.store(not_taken, Ordering::Relaxed);
            let ctx = Arc::into_raw(Arc::clone(&me)) as *mut c_void;
            unsafe { gh_screen_dispatch_main_async(Some(cb_refresh_ui), ctx) };
        });
    }

    fn shutdown(&self) {
        if self.stopping.swap(true, Ordering::AcqRel) {
            return;
        }
        // Only a regular viewer that is still showing a running guest. The
        // agent rechecks the setting and run state. No action on a crash,
        // automatic close after power-off, or a timed diagnostics session.
        if self.pid_file.lock().unwrap().is_some() && self.status.lock().unwrap().state == "running" {
            let reply = self
                .agent
                .ask(serde_json::json!({"op":"close", "machine": self.machine.id}), Duration::from_secs(2));
            if let Some(reason) = reply["error"].as_str() {
                eprintln!("guesthouse-screen: close: {reason}");
            }
        }
        apps::stop(self);
        self.resources.lock().unwrap().stop();
        {
            let mut s = self.ticker_stop.0.lock().unwrap();
            *s = true;
            self.ticker_stop.1.notify_all();
        }
        {
            let mut m = self.metal.0.lock().unwrap();
            m.stop = true;
            let _ = m.mailbox.clear_pending();
            let rel = m.gpu_slots.drain_all();
            drop(m);
            for r in rel {
                self.release_slot(r.generation, r.slot);
            }
            self.metal.1.notify_all();
        }
        if let Some(h) = self.present_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.ticker_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        // The app owns the session until process exit. Release staged Finder
        // files explicitly once the clipboard ticker can no longer use them.
        {
            let mut input = self.input.lock().unwrap();
            input.transfers.cancel();
            input.clipboard = None;
        }
        self.media.shutdown();
        // Serialize with the last frame. BYE frees all holds just like RELEASE.
        unsafe {
            crate::ffi::dispatch_sync_f(
                self.frames_queue,
                (self as *const Self).cast_mut().cast(),
                cb_detach_layer,
            )
        };
        let f = self.frames.lock().unwrap();
        drop(self.layer_idle.wait_timeout_while(f, Duration::from_millis(300), |f| f.ring.held_count() > 0));
        self.close_sub();
        self.report_intervals();
        self.agent.close();
        self.input.lock().unwrap().handle_release(self.ui, false);
        if let Some(path) = self.pid_file.lock().unwrap().take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for ScreenSession {
    fn drop(&mut self) {
        // An outstanding XPC reply can still enqueue its cleanup after shutdown.
        unsafe { dispatch_release(self.frames_queue) };
    }
}

struct SessionAgentEvents {
    weak: std::sync::Weak<ScreenSession>,
}

impl AgentEvents for SessionAgentEvents {
    fn on_list_applied(
        &self,
        statuses: HashMap<String, MachineStatus>,
        shares: HashMap<String, ShareStatus>,
    ) {
        let Some(s) = self.weak.upgrade() else { return };
        let st = statuses.get(&s.machine.id).cloned().unwrap_or_else(MachineStatus::off);
        if st.is_alive() {
            s.was_alive.store(true, Ordering::Relaxed);
        }
        *s.status.lock().unwrap() = st;
        *s.share.lock().unwrap() = shares.get(&s.machine.id).cloned().unwrap_or_default();
        s.refresh_ui();
    }

    fn on_state_changed(&self, machine: String, status: MachineStatus) {
        let Some(s) = self.weak.upgrade() else { return };
        if machine != s.machine.id {
            return;
        }
        if status.is_alive() {
            s.was_alive.store(true, Ordering::Relaxed);
        } else if status.closes_window(s.was_alive.load(Ordering::Relaxed)) {
            unsafe { gh_screen_app_terminate() };
        }
        let before = std::mem::replace(&mut *s.status.lock().unwrap(), status.clone());
        if let Some(why) = status.held_up(&before) {
            unsafe { gh_screen_ui_alert(s.ui, cstr("May Not Shut Down").as_ptr(), cstr(why).as_ptr()) };
        }
        s.refresh_ui();
    }

    fn on_share_changed(&self, machine: String, share: ShareStatus) {
        let Some(s) = self.weak.upgrade() else { return };
        if machine != s.machine.id {
            return;
        }
        *s.share.lock().unwrap() = share;
        s.refresh_ui();
    }

    fn on_disconnected(&self) {
        if let Some(s) = self.weak.upgrade() {
            s.refresh_ui();
        }
    }
}
