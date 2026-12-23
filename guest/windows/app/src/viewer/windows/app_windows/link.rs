//! Messages to the host, its connection, and the requests it sends.

use super::form::{begin_invoke, desktop_line};
use super::json::{Value, num, parse_object, text};
use super::native::*;
use super::state::*;
use crate::viewer::answer_to_caller;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_MOUSE, SendInput};
use windows_sys::Win32::UI::WindowsAndMessaging::{BringWindowToTop, SetForegroundWindow};

// A window is told of once its size has stood for a moment and its cell holds all of it. The dialog that opens a file
// comes at one size and takes the size it had last time 0.1 s later, and its cell keeps the first size until it has been
// moved to where the second fits. The host opened its window at the first, its desktop placed it by that, and at the
// second it reached out over the screen's edge (measured on KWin: 742x668, then 1468x1012, 12 px left of the screen).
pub const NEW_SIZE_STILL_MS: i64 = 200;
pub const NEW_SIZE_MOST_MS: i64 = 1500;

// ================================================================ Messages to the host
/// The text as a JSON string, escaped as the C# escaped it.
pub fn js(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

fn rc(out: &mut String, name: &str, x: i32, y: i32, w: i32, h: i32) {
    out.push_str(&format!(",\"{name}\":{{\"x\":{x},\"y\":{y},\"w\":{w},\"h\":{h}}}"));
}

fn b(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

// A window with no place yet (one that waits for the screen to grow, see Waiting) has no picture: the host shows it as covered.
pub fn state_of(c: &Cell) -> &'static str {
    if c.iconic {
        "minimized"
    } else if c.hidden || (!c.popup && !c.placed) {
        "covered"
    } else {
        "shown"
    }
}

/// One cell as the layout gives it, with the radius of its corners (CornerOf) and the overlay's origin.
pub fn cell_json(out: &mut String, c: &Cell, vx: i32, vy: i32, corner: i32) {
    out.push_str(&format!("{{\"id\":\"{}\"", c.src));
    out.push_str(&format!(",\"pid\":{}", c.pid));
    out.push_str(",\"exe\":");
    js(out, &c.exe);
    out.push_str(",\"app\":");
    js(out, &c.app);
    out.push_str(",\"name\":");
    js(out, &c.name);
    out.push_str(",\"cls\":");
    js(out, &c.cls);
    out.push_str(",\"title\":");
    js(out, &c.title);
    // cell: screen coordinates of the picture's top-left; w,h = size shown, 0 when not placed
    let w = if c.placed { c.cell_w.min(c.src_w - c.in_l - c.in_r) } else { 0 };
    let h = if c.placed { c.cell_h.min(c.src_h - c.in_t - c.in_b) } else { 0 };
    rc(out, "cell", if c.placed { vx + c.x } else { 0 }, if c.placed { vy + c.y } else { 0 }, w, h);
    // where the window really is: where input goes
    rc(
        out,
        "frame",
        c.frame.l + c.in_l,
        c.frame.t + c.in_t,
        c.frame.r - c.frame.l - c.in_l - c.in_r,
        c.frame.b - c.frame.t - c.in_t - c.in_b,
    );
    out.push_str(&format!(",\"popup\":{}", b(c.popup)));
    let parent = if c.parent == 0 { String::new() } else { c.parent.to_string() };
    out.push_str(&format!(",\"parent\":\"{parent}\""));
    let owner = if c.owner_cell == 0 { String::new() } else { c.owner_cell.to_string() };
    out.push_str(&format!(",\"owner\":\"{owner}\""));
    let (rel_x, rel_y) = if c.has_rel { (c.rel_x, c.rel_y) } else { (0, 0) };
    out.push_str(&format!(",\"rel\":{{\"x\":{rel_x},\"y\":{rel_y}}}"));
    out.push_str(&format!(",\"state\":\"{}\"", state_of(c)));
    out.push_str(&format!(",\"overflow\":{}", b(c.overflow)));
    out.push_str(&format!(",\"focus\":{}", b(c.fg)));
    out.push_str(&format!(",\"caption\":{{\"h\":{},\"buttons_w\":{}}}", c.caption_h, c.buttons_w));
    out.push_str(&format!(",\"resizable\":{}", b(!c.popup && (c.style & WS_THICKFRAME) != 0)));
    out.push_str(&format!(",\"corner\":{corner}"));
    out.push_str(&format!(",\"maximized\":{}}}", c.maximized));
}

// The radius of the rounded corners Windows 11 draws on a window, in pixels: 8 at 100 %, scaled with the window's dpi,
// 4 for the small preference, none when maximized, when the program opts out, for a popup, or on a system that does not round.
fn corner_of(c: &Cell) -> i32 {
    if c.popup || c.iconic {
        return if c.popup { 0 } else { 8 };
    }
    if is_zoomed(c.src) {
        return 0;
    }
    // absent before Windows 11
    let Some(preference) = dwm_int(c.src, DWMWA_WINDOW_CORNER_PREFERENCE) else { return 0 };
    if preference == DWMWCP_DONOTROUND {
        return 0;
    }
    // SAFETY: a plain query.
    let mut dpi = unsafe { GetDpiForWindow(hwnd(c.src)) };
    if dpi == 0 {
        dpi = 96;
    }
    let radius = if preference == DWMWCP_ROUNDSMALL { 4.0 } else { 8.0 };
    (radius * f64::from(dpi) / 96.0).round_ties_even() as i32
}

pub fn screen_json(w: i32, h: i32) -> String {
    format!("{{\"w\":{w},\"h\":{h}}}")
}

pub fn hello_line(session: &str, w: i32, h: i32, scale: i32) -> String {
    format!(
        "{{\"t\":\"hello\",\"v\":{PROTOCOL_VERSION},\"session\":\"{session}\",\"screen\":{},\"scale\":{scale}}}",
        screen_json(w, h)
    )
}

pub fn answer_line(n: i64, ok: bool, error: &str) -> String {
    let mut line = format!("{{\"t\":\"answer\",\"re\":{n},\"ok\":{}", b(ok));
    if !ok {
        line.push_str(",\"error\":");
        js(&mut line, error);
    }
    line.push('}');
    line
}

pub fn answer(link: &Link, n: i64, ok: bool, error: &str) {
    link.send(answer_line(n, ok, error));
}

pub fn still(c: &mut Cell, now: i64, ov_w: i32, ov_h: i32) -> bool {
    if c.told {
        return true;
    }
    if c.src_w != c.still_w || c.src_h != c.still_h {
        c.still_w = c.src_w;
        c.still_h = c.src_h;
        c.still_at = now;
    }
    let whole = c.move_at == 0
        && c.cell_w == (c.src_w - c.in_l - c.in_r).min(ov_w)
        && c.cell_h == (c.src_h - c.in_t - c.in_b).min(ov_h);
    if (now - c.still_at < NEW_SIZE_STILL_MS || !whole) && now - c.born_at < NEW_SIZE_MOST_MS {
        return false;
    }
    c.told = true;
    true
}

/// The cells the layout tells of, in their order of coming.
// A popup waits until its margins are known, and a window until it has had a place (see Waiting): one the host heard of
// first with no place opened as a 1x1 host window, and stayed so (measured with Word).
pub fn layout_cells(cells: &mut Cells, now: i64, ov_w: i32, ov_h: i32) -> Vec<Hwnd> {
    let mut list: Vec<(i32, Hwnd)> = Vec::new();
    for c in cells.values_mut() {
        if c.active && c.in_done && c.id_settled && (c.popup || (c.ever_placed && still(c, now, ov_w, ov_h)))
        {
            list.push((c.order, c.src));
        }
    }
    // A popup goes only with the window it belongs to, directly or through other popups: one of a program with no
    // app window here (the shell's own tips and menus) would be a host popup with no window to hang on.
    loop {
        let ids: std::collections::HashSet<Hwnd> = list.iter().map(|&(_, h)| h).collect();
        let before = list.len();
        list.retain(|&(_, h)| {
            let c = &cells[h];
            !(c.popup && (c.parent == 0 || !ids.contains(&c.parent)))
        });
        if list.len() == before {
            break;
        }
    }
    list.sort_by_key(|&(order, _)| order);
    list.into_iter().map(|(_, h)| h).collect()
}

impl Helper {
    pub fn hello_line(&self) -> String {
        hello_line(&self.session, self.ov_w, self.ov_h, self.percent_now())
    }

    // Builds the layout from the current cells and, when something in it changed, sends the whole of it again.
    pub fn layout_step(&mut self) {
        let list = layout_cells(&mut self.cells, now(), self.ov_w, self.ov_h);
        let mut core = format!("\"screen\":{},\"cells\":[", screen_json(self.ov_w, self.ov_h));
        for (i, &h) in list.iter().enumerate() {
            if i > 0 {
                core.push(',');
            }
            let c = &self.cells[h];
            cell_json(&mut core, c, self.vx, self.vy, corner_of(c));
        }
        core.push(']');
        if core != self.last_core || self.seq == 0 {
            self.seq += 1;
            self.last_layout = format!("{{\"t\":\"layout\",\"seq\":{},{core}}}", self.seq);
            self.last_core = core;
            if let Some(link) = self.current().filter(|link| link.greeted()) {
                if self.held(now()) {
                    self.held_back = true;
                } else {
                    link.send_layout(self.last_layout.clone());
                }
            }
        }
        self.display_step(false);
    }

    // ================================================================ What the host is not told for a moment
    // A host opens a window for every cell it hears of, at the size the cell has. When its link comes up, Windows' scale is
    // whatever Windows had and the screen whatever it was: the host asks for its own, and every window changed size under the
    // user's eyes (measured: a window opened at 200 %, 2256x1271, and was 1408x793 two seconds later, with two changes of mode).
    // So the layout waits: for the host's scale, which it asks for as its link comes up, for the programs to lay themselves
    // out at it, and for the larger screen the windows then need. Each wait has a limit. A change of scale later, and the scale
    // Windows takes by itself for a moment at a new mode (Work), are held back the same way. The display line is held only
    // while a scale settles: the host needs it to ask for the screen.
    pub fn held(&mut self, now: i64) -> bool {
        // Windows at a scale of its own is put back before the host hears of its windows
        self.keep_scale();
        if now < self.hold_until {
            return true;
        }
        self.greeting && now < self.greet_at + GREET_MOST_MS && self.need_unmet()
    }

    // Whether the windows need a larger screen than the one the cells are packed into: the host sets one when it has heard so.
    // Not the screen Windows has by now: Windows has the new size before this form is told of it, and a pass between the two
    // let go of a layout packed into the old screen, with one window laid over the others. The host closed their windows and
    // opened them again a second later (measured: three windows, the monitor's scale from 1 to 1.25).
    fn need_unmet(&mut self) -> bool {
        self.need().is_some_and(|(w, h)| w > self.ov_w || h > self.ov_h)
    }

    pub fn hold(&mut self, until: i64) {
        if until > self.hold_until {
            self.hold_until = until;
        }
        self.held_back = true;
        self.kick();
    }

    // The wait is over: the host hears what there is now, and a program that waited for the scale is started (Launch).
    pub fn release_held(&mut self, now: i64) {
        if !self.waiting_launches.is_empty()
            && (self.scale_settled || now >= self.launch_by || (self.held_back && !self.held(now)))
        {
            self.scale_settled = true;
            let go = std::mem::take(&mut self.waiting_launches);
            self.launch_by = 0;
            for one in go {
                start_program(one);
            }
        }
        if !self.held_back || self.held(now) {
            return;
        }
        self.held_back = false;
        self.greeting = false;
        self.scale_settled = true;
        let Some(link) = self.current().filter(|link| link.greeted()) else { return };
        self.display_step(false);
        link.send_layout(self.last_layout.clone());
    }

    // On the UI thread, so that what the host is told first is what the helper is in.
    pub(super) fn greet(&mut self, link: &Arc<Link>) {
        // The host's own connection hears of the windows once its scale is theirs (Held); a command's looks at what there is.
        if !link.side {
            let now = now();
            self.greeting = true;
            self.greet_at = now;
            self.hold(now + GREET_HOLD_MS);
        }
        link.set_greeted();
        link.send(self.hello_line());
        if self.seq == 0 {
            self.layout_step();
        }
        if link.side {
            link.send_layout(self.last_layout.clone());
        }
        if self.desktop_kind != "normal" {
            link.send(desktop_line(self.desktop_kind));
        }
        self.last_display = self.display_line();
        link.send(self.last_display.clone());
    }

    // ================================================================ Requests
    pub fn cell_of(&self, id: &str) -> Option<Hwnd> {
        // digits only, as long.TryParse with NumberStyles.None takes them
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let handle = id.parse::<i64>().ok()? as Hwnd;
        self.cells.get(handle).filter(|c| c.active).map(|c| c.src)
    }

    pub(super) fn on_request(&mut self, link: &Arc<Link>, line: &str) {
        let Some(r) = parse_object(line) else { return };
        let n = num(&r, "n", -1);
        let done = catch_unwind(AssertUnwindSafe(|| self.request(link, n, &r)));
        if let Err(panic) = done {
            let why = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|why| (*why).to_owned()))
                .unwrap_or_default();
            answer(link, n, false, &why);
        }
    }

    fn request(&mut self, link: &Arc<Link>, n: i64, r: &Value) {
        let kind = text(r, "t");
        // A side connection looks and starts programs. What changes a window belongs to the driving connection.
        if link.side
            && ["focus", "blur", "minimize", "restore", "resize", "close", "scale", "screen", "can"]
                .contains(&kind.as_str())
        {
            answer(link, n, false, &format!("a side connection cannot {kind} a window"));
            return;
        }
        match kind.as_str() {
            "layout" => {
                // The host's own link asks for the layout as it comes up: held back, it hears of it when the wait is over.
                if !link.side && self.held(now()) {
                    self.held_back = true;
                } else {
                    link.send_layout(self.last_layout.clone());
                }
                answer(link, n, true, "");
            }
            "focus" => self.wait(link, n, "focus", r),
            "blur" => {
                self.blur();
                answer(link, n, true, "");
            }
            "minimize" => self.wait(link, n, "minimize", r),
            "restore" => self.wait(link, n, "restore", r),
            "resize" => self.wait(link, n, "resize", r),
            "close" => self.close_window(link, n, r),
            "launch" => self.launch(link, n, r),
            "apps" => super::apps::apps(link.clone(), n, text(r, "icons") != "False"),
            "icon" => self.icon_of(link, n, r),
            "scale" => self.on_scale_request(link, n, r),
            "screen" => self.on_screen_request(link, n, r),
            "can" => {
                self.shared.host_maximizes.store(text(r, "maximize") == "True", Ordering::SeqCst);
                answer(link, n, true, "");
            }
            _ => answer(link, n, false, &format!("this helper does not know the request {}", text(r, "t"))),
        }
    }

    // The host's focus went to something that is not a window of this guest. Windows' own desktop takes it here, as after
    // a click on it: an open menu closes, and the window that had the focus is drawn as one that has not.
    fn blur(&mut self) {
        self.pending.retain(|p| p.kind != "focus");
        let desktop = shell_window();
        if desktop != 0 && self.cells.contains(foreground_window()) {
            give_focus(desktop);
        }
    }

    // Starts a request that Windows takes its time over, and answers it from what the window is found to be.
    fn wait(&mut self, link: &Arc<Link>, n: i64, kind: &'static str, r: &Value) {
        let Some(h) = self.cell_of(&text(r, "id")).filter(|&h| is_window(h)) else {
            answer(link, n, false, "no window has that id");
            return;
        };
        let mut p = Pending { link: link.clone(), n, kind, win: h, deadline: 0, next_try: 0, w: 0, h: 0 };
        let now = now();
        match kind {
            "minimize" => p.deadline = now + MINIMIZE_WAIT_MS,
            "restore" => p.deadline = now + RESTORE_WAIT_MS,
            "focus" => {
                if self.cells[h].popup {
                    answer(link, n, false, "a popup takes no focus");
                    return;
                }
                p.win = focus_target(h);
                p.deadline = now + FOCUS_WAIT_MS;
                // The host window got the focus, so an overflow cell lying under others comes to the top.
                self.order_counter += 1;
                let c = &mut self.cells[h];
                c.stamp = self.order_counter;
                c.thumb_dirty = true;
                self.kick();
            }
            "resize" => {
                p.w = num(r, "w", 0) as i32;
                p.h = num(r, "h", 0) as i32;
                let c = &self.cells[h];
                if c.popup || (c.style & WS_THICKFRAME) == 0 {
                    answer(link, n, false, "this window cannot be resized");
                    return;
                }
                if c.iconic {
                    answer(link, n, false, "a minimized window cannot be resized");
                    return;
                }
                if p.w < MIN_CELL_SIDE || p.h < MIN_CELL_SIDE {
                    answer(link, n, false, "the size is too small");
                    return;
                }
                p.w = p.w.min(self.ov_w);
                p.h = p.h.min(self.ov_h);
                p.deadline = now + RESIZE_WAIT_MS;
                // Windows' size includes the invisible border around the frame.
                let outer_w = p.w + (c.win.r - c.win.l) - (c.frame.r - c.frame.l);
                let outer_h = p.h + (c.win.b - c.win.t) - (c.frame.b - c.frame.t);
                // A maximized window takes no size: it comes out of that at the size asked for. A tiling desktop asks for one at once.
                if is_zoomed(h) {
                    if !self.unmaximize(h, outer_w, outer_h) {
                        answer(link, n, false, "the maximized window could not be restored");
                        return;
                    }
                } else {
                    set_window_pos(
                        h,
                        0,
                        0,
                        0,
                        outer_w,
                        outer_h,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                    );
                }
                let c = &mut self.cells[h];
                // the host's size stands, not one owed from before the screen changed
                c.away_w = 0;
                c.away_h = 0;
                // Its cell is placed anew at once, not after the wait a user's drag gets.
                c.move_at = now + 1;
            }
            _ => {}
        }
        self.pending.push(p);
        self.check_pending();
        if !self.pending.is_empty() {
            self.start_pending_timer();
        }
    }

    pub fn check_pending(&mut self) {
        let now = now();
        let all = std::mem::take(&mut self.pending);
        let mut left = Vec::new();
        for mut p in all {
            let (mut done, mut ok) = (false, false);
            let mut failure = "";
            let h = p.win;
            if !is_window(h) {
                done = true;
                failure = "the window is gone";
            } else {
                match p.kind {
                    "minimize" => {
                        if is_iconic(h) {
                            done = true;
                            ok = true;
                        } else if now >= p.next_try {
                            show_window_async(h, SW_MINIMIZE);
                            p.next_try = now + RESTORE_RETRY_MS * 2;
                        }
                        failure = "Windows did not minimize the window";
                    }
                    "restore" => {
                        // A restore asked for during the minimize animation is ignored, so it is asked again until the window is up.
                        if !is_iconic(h) {
                            done = true;
                            ok = true;
                            give_focus(h);
                        } else if now >= p.next_try {
                            show_window_async(h, SW_RESTORE);
                            p.next_try = now + RESTORE_RETRY_MS;
                        }
                        failure = "Windows did not restore the window";
                    }
                    "focus" => {
                        if foreground_window() == h {
                            done = true;
                            ok = true;
                        } else if now >= p.next_try {
                            give_focus(h);
                            p.next_try = now + FOCUS_RETRY_MS;
                        }
                        failure = "Windows kept the focus elsewhere";
                    }
                    "resize" => {
                        if dwm_rect(h, DWMWA_EXTENDED_FRAME_BOUNDS)
                            .is_some_and(|f| f.r - f.l == p.w && f.b - f.t == p.h)
                        {
                            done = true;
                            ok = true;
                        }
                        failure = "the window did not take the size";
                    }
                    _ => {}
                }
            }
            if !done && now >= p.deadline {
                done = true;
            }
            if done {
                answer(&p.link, p.n, ok, failure);
            } else {
                left.push(p);
            }
        }
        // Requests that came while these were looked at go after them.
        left.append(&mut self.pending);
        self.pending = left;
        if self.pending.is_empty() {
            self.stop_pending_timer();
        }
    }

    // WM_CLOSE, as the title bar's close button sends it. The program may ask to save, and then the cell stays: the answer says the request was sent.
    fn close_window(&mut self, link: &Arc<Link>, n: i64, r: &Value) {
        let Some(h) = self.cell_of(&text(r, "id")) else {
            answer(link, n, false, "no window has that id");
            return;
        };
        if post_message(h, WM_CLOSE) {
            answer(link, n, true, "");
        } else {
            answer(link, n, false, "the window did not take the close message");
        }
    }

    // Starts a program the way Explorer would, from a thread of its own, as that can take a moment.
    fn launch(&mut self, link: &Arc<Link>, n: i64, r: &Value) {
        let (mut path, args, app) = (text(r, "path"), text(r, "args"), text(r, "app"));
        if path.is_empty() && !app.is_empty() {
            let packaged = super::apps::packaged_path(&app);
            match packaged.map_or_else(|| super::apps::shortcut_of(&app), |path| Ok(Some(path))) {
                Ok(Some(found)) => path = found,
                Ok(None) => {
                    answer(link, n, false, "no program in the Start menu has that id");
                    return;
                }
                Err(why) => {
                    answer(link, n, false, &why);
                    return;
                }
            }
        }
        if path.is_empty() {
            answer(link, n, false, "launch needs a path or an app");
            return;
        }
        if let Some(own) = super::apps::system_program(&path) {
            path = own;
        }
        let go = LaunchJob { link: link.clone(), n, path, args };
        // The first program of a helper's life waits for the host's scale (Held), which the host that shows it sets as its
        // link comes up: a program that Windows starts at one scale and that does not follow a change of it is drawn at that
        // one, and blurred, for as long as it runs. With no host in LaunchWaitMs the scale Windows has is the one.
        if !link.side || self.scale_settled {
            start_program(go);
            return;
        }
        self.waiting_launches.push(go);
        if self.launch_by == 0 {
            self.launch_by = now() + LAUNCH_WAIT_MS;
        }
        self.kick();
    }
}

// A window that a modal dialog has disabled takes no input, and given the focus it would keep it from the dialog, which
// then sits unseen behind it. The focus goes to the window Windows says is the enabled one it owns, as a click on it would.
fn focus_target(h: Hwnd) -> Hwnd {
    if (window_long(h, GWL_STYLE) & WS_DISABLED) == 0 {
        return h;
    }
    let enabled = get_window(h, GW_ENABLEDPOPUP);
    if enabled != 0 && is_window_visible(enabled) { enabled } else { h }
}

// SetForegroundWindow is refused to a program that did not get the last input. So this one sends an input that does nothing, and joins
// the input of the thread that has the focus: with a packaged program in front, joining alone was refused (seen with Calculator).
fn give_focus(h: Hwnd) -> bool {
    // BringWindowToTop would wait for a stuck window, on the helper's only UI thread
    if is_hung(h) {
        return false;
    }
    if is_iconic(h) {
        show_window_async(h, SW_RESTORE);
    }
    let foreground = foreground_window();
    let foreground_thread = if is_hung(foreground) { 0 } else { thread_process(foreground).0 };
    // SAFETY: plain requests about threads and windows.
    unsafe {
        let mine = GetCurrentThreadId();
        let joined = foreground_thread != 0
            && foreground_thread != mine
            && AttachThreadInput(mine, foreground_thread, 1) != 0;
        // Neither a movement nor a button.
        let nothing = INPUT { r#type: INPUT_MOUSE, ..Default::default() };
        SendInput(1, &nothing, size_of::<INPUT>() as i32);
        BringWindowToTop(hwnd(h));
        SetForegroundWindow(hwnd(h));
        if joined {
            AttachThreadInput(mine, foreground_thread, 0);
        }
    }
    foreground_window() == h
}

fn start_program(go: LaunchJob) {
    std::thread::spawn(move || match super::apps::shell_start(&go.path, &go.args) {
        Ok(()) => answer(&go.link, go.n, true, ""),
        Err(why) => answer(&go.link, go.n, false, &why),
    });
}

// ================================================================ The host's connection
pub fn listen(shared: &Arc<Shared>) {
    // With the port taken or the listener gone there is nothing to serve, and the helper that is not listening ends so it can be started again.
    let Ok(listener) = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], PORT))) else {
        std::process::exit(1)
    };
    loop {
        let Ok((client, from)) = listener.accept() else { std::process::exit(1) };
        let shared = shared.clone();
        std::thread::spawn(move || serve(&shared, client, from));
    }
}

/// Lines from a connection, read as the C# read them a byte at a time: a line of at most `limit` bytes
/// before its end, and within a deadline for the whole line when there is one.
pub struct Lines {
    stream: TcpStream,
    pending: Vec<u8>,
}

impl Lines {
    pub fn new(stream: TcpStream) -> Lines {
        Lines { stream, pending: Vec::new() }
    }

    /// One line, None when the other end closed, the line is too long, or it is not whole within the deadline.
    pub fn read_line(&mut self, limit: usize, within: Option<Duration>) -> Option<String> {
        let until = within.map(|within| Instant::now() + within);
        let mut looked = 0;
        loop {
            if let Some(end) =
                self.pending[looked..].iter().position(|&byte| byte == b'\n').map(|at| at + looked)
            {
                if end > limit {
                    return None;
                }
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                let text = String::from_utf8_lossy(&line[..end]).into_owned();
                return Some(text.trim_end_matches('\r').to_owned());
            }
            looked = self.pending.len();
            if self.pending.len() > limit {
                return None;
            }
            let timeout = match until {
                Some(until) => {
                    Some(until.checked_duration_since(Instant::now()).filter(|left| !left.is_zero())?)
                }
                None => None,
            };
            self.stream.set_read_timeout(timeout).ok()?;
            let mut buffer = [0u8; 4096];
            match self.stream.read(&mut buffer) {
                Ok(0) => return None,
                Ok(read) => self.pending.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    }

    /// Whether more has come, or the connection ended, within the wait (Socket.Poll for reading), and
    /// whether anything is there to read (Available).
    fn poll(&mut self, wait: Duration) -> (bool, bool) {
        if !self.pending.is_empty() {
            return (true, true);
        }
        if self.stream.set_read_timeout(Some(wait)).is_err() {
            return (true, false);
        }
        let mut one = [0u8; 1];
        let seen = match self.stream.peek(&mut one) {
            Ok(0) => (true, false),
            Ok(_) => (true, true),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                (false, false)
            }
            Err(_) => (true, false),
        };
        let _ = self.stream.set_read_timeout(None);
        seen
    }
}

/// Shows the caller that this has the key and has it show the same, by the proof in [`crate::viewer`]:
/// the words after the caller's proof, or None for a caller that hasn't the key, which gets no answer.
/// `mine` is this connection's nonce.
pub fn answer_caller(
    stream: &mut TcpStream,
    lines: &mut Lines,
    key: &str,
    mine: &str,
) -> Option<Vec<String>> {
    stream.write_all(format!("{mine}\n").as_bytes()).ok()?;
    let line = lines.read_line(PROOF_MAX_BYTES, Some(Duration::from_millis(PROOF_WAIT_MS)))?;
    let (answer, more) = answer_to_caller(key, mine, &line)?;
    stream.write_all(format!("{answer}\n").as_bytes()).ok()?;
    Some(more)
}

fn serve(shared: &Arc<Shared>, client: TcpStream, from: SocketAddr) {
    let mut link: Option<Arc<Link>> = None;
    let (mut counted, mut waiting) = (false, false);
    serve_inner(shared, &client, from, &mut link, &mut counted, &mut waiting);
    if waiting {
        shared.unauthenticated.fetch_sub(1, Ordering::SeqCst);
    }
    if let Some(link) = link {
        {
            let mut links = shared.links();
            if links.current.as_ref().is_some_and(|current| Arc::ptr_eq(current, &link)) {
                links.current = None;
            }
            if counted {
                links.side_links -= 1;
            }
        }
        link.close();
    }
    let _ = client.shutdown(std::net::Shutdown::Both);
}

fn serve_inner(
    shared: &Arc<Shared>,
    client: &TcpStream,
    from: SocketAddr,
    link: &mut Option<Arc<Link>>,
    counted: &mut bool,
    waiting: &mut bool,
) -> Option<()> {
    if from.ip() != IpAddr::V4(HOST_ADDRESS) {
        return None;
    }
    if shared.unauthenticated.fetch_add(1, Ordering::SeqCst) + 1 > UNAUTHENTICATED_MAX {
        shared.unauthenticated.fetch_sub(1, Ordering::SeqCst);
        return None;
    }
    *waiting = true;
    let _ = client.set_nodelay(true);
    client.set_write_timeout(Some(Duration::from_millis(WRITE_TIMEOUT_MS))).ok()?;
    let mut writer = client.try_clone().ok()?;
    let mut lines = Lines::new(client.try_clone().ok()?);
    let mine = crate::viewer::windows::nonce()?;
    let more = answer_caller(&mut writer, &mut lines, &shared.key, &mine)?;
    // "side" after the caller's proof: a command's connection, which does not take the viewer's.
    let side = more.len() == 1 && more[0] == "side";
    if more.len() > 1 || (more.len() == 1 && !side) {
        return None;
    }
    *waiting = false;
    shared.unauthenticated.fetch_sub(1, Ordering::SeqCst);
    let mine = Arc::new(Link::new(super::state::Output::Tcp(client.try_clone().ok()?), side));
    *link = Some(mine.clone());
    if side {
        let mut links = shared.links();
        if links.side_links >= SIDE_LINKS_MAX {
            return None;
        }
        links.side_links += 1;
        *counted = true;
    } else {
        // A connection the host gave up on can still come through: QEMU goes on knocking for a helper that was not
        // listening yet and brings the token along once one is (measured: 18 s after a viewer's start, its link was
        // taken by such a connection, which was over at once, and the viewer had to connect again). The host closed
        // it long before, so it is at its end as soon as its token is read, and takes nobody's place.
        let (readable, available) = lines.poll(Duration::from_millis(GHOST_WAIT_MS));
        if readable && !available {
            return None;
        }
        let old = shared.links().current.replace(mine.clone());
        // what the last host could do is not what this one can: it says so again
        shared.host_maximizes.store(false, Ordering::SeqCst);
        if let Some(old) = old {
            old.close();
        }
    }
    let writing = mine.clone();
    std::thread::spawn(move || writing.write_loop());
    let greeted = mine.clone();
    begin_invoke(shared, Box::new(move |helper: &mut Helper| helper.greet(&greeted)));
    while let Some(line) = lines.read_line(LINE_MAX_BYTES, None) {
        let asked = mine.clone();
        begin_invoke(shared, Box::new(move |helper: &mut Helper| helper.on_request(&asked, &line)));
    }
    None
}
