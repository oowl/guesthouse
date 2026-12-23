// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Parsing and key/button translation for `<run_dir>/vmm.sock` `send_input` and `send_key` RPCs.

use serde_json::Value;

use crate::traits::VmmInputEvent;

/// Maximum number of event objects permitted in one `{"op": "send_input"}` JSON-RPC request.
pub const MAX_INPUT_EVENTS_PER_RPC: usize = 128;

/// Highest accepted Linux evdev keycode (`KEY_MAX = 0x2ff`).
pub const MAX_EVDEV_KEY: u16 = 767;

/// Canonical Kosm-Input button codes (matching `shared/kosm-bus-proto` & `mac/host/src/input_ring`).
pub const KOSM_BTN_LEFT: u32 = 0;
pub const KOSM_BTN_MIDDLE: u32 = 1;
pub const KOSM_BTN_RIGHT: u32 = 2;
pub const KOSM_BTN_WHEEL_UP: u32 = 3;
pub const KOSM_BTN_WHEEL_DOWN: u32 = 4;
pub const KOSM_BTN_SIDE: u32 = 5;
pub const KOSM_BTN_EXTRA: u32 = 6;
pub const KOSM_BTN_WHEEL_LEFT: u32 = 7;
pub const KOSM_BTN_WHEEL_RIGHT: u32 = 8;

/// Linux evdev `BTN_*` mouse button codes (`linux/input-event-codes.h`).
const EVDEV_BTN_LEFT: u32 = 272;
const EVDEV_BTN_RIGHT: u32 = 273;
const EVDEV_BTN_MIDDLE: u32 = 274;
const EVDEV_BTN_SIDE: u32 = 275;
const EVDEV_BTN_EXTRA: u32 = 276;

/// Returns `true` for stateful pointer buttons that should be released on client disconnect.
#[inline]
pub fn is_stateful_button(code: u32) -> bool {
    matches!(code, KOSM_BTN_LEFT | KOSM_BTN_MIDDLE | KOSM_BTN_RIGHT | KOSM_BTN_SIDE | KOSM_BTN_EXTRA)
}

/// Translate a QEMU `QKeyCode` (or common MCP alias) into a Linux evdev `KEY_*` keycode.
pub fn qcode_to_evdev(qcode: &str) -> Option<u16> {
    let code = match qcode.trim().to_ascii_lowercase().as_str() {
        "esc" | "escape" => 1,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "minus" => 12,
        "equal" => 13,
        "backspace" => 14,
        "tab" => 15,
        "q" => 16,
        "w" => 17,
        "e" => 18,
        "r" => 19,
        "t" => 20,
        "y" => 21,
        "u" => 22,
        "i" => 23,
        "o" => 24,
        "p" => 25,
        "bracket_left" => 26,
        "bracket_right" => 27,
        "ret" | "enter" | "return" => 28,
        "ctrl" | "control" | "lctrl" => 29,
        "a" => 30,
        "s" => 31,
        "d" => 32,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        "semicolon" => 39,
        "apostrophe" => 40,
        "grave_accent" => 41,
        "shift" | "lshift" => 42,
        "backslash" => 43,
        "z" => 44,
        "x" => 45,
        "c" => 46,
        "v" => 47,
        "b" => 48,
        "n" => 49,
        "m" => 50,
        "comma" => 51,
        "dot" => 52,
        "slash" => 53,
        "shift_r" | "rshift" => 54,
        "kp_multiply" => 55,
        "alt" | "lalt" => 56,
        "spc" | "space" => 57,
        "caps_lock" | "capslock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "num_lock" => 69,
        "scroll_lock" => 70,
        "kp_7" => 71,
        "kp_8" => 72,
        "kp_9" => 73,
        "kp_subtract" => 74,
        "kp_4" => 75,
        "kp_5" => 76,
        "kp_6" => 77,
        "kp_add" => 78,
        "kp_1" => 79,
        "kp_2" => 80,
        "kp_3" => 81,
        "kp_0" => 82,
        "kp_decimal" => 83,
        "less" => 86,
        "f11" => 87,
        "f12" => 88,
        "ro" => 89,
        "henkan" => 92,
        "katakanahiragana" => 93,
        "muhenkan" => 94,
        "kp_enter" => 96,
        "ctrl_r" | "rctrl" => 97,
        "kp_divide" => 98,
        "print" | "sysrq" => 99,
        "alt_r" | "ralt" => 100,
        "home" => 102,
        "up" => 103,
        "pgup" | "pageup" | "page_up" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pgdn" | "pagedown" | "page_down" => 109,
        "insert" => 110,
        "delete" | "del" => 111,
        "audiomute" => 113,
        "volumedown" => 114,
        "volumeup" => 115,
        "power" => 116,
        "kp_equals" => 117,
        "pause" => 119,
        "kp_comma" => 121,
        "lang1" => 122,
        "lang2" => 123,
        "yen" => 124,
        "meta_l" | "super" | "meta" | "win" | "cmd" => 125,
        "meta_r" => 126,
        "compose" => 127,
        "stop" => 128,
        "again" => 129,
        "undo" => 131,
        "front" => 132,
        "copy" => 133,
        "paste" => 135,
        "find" => 136,
        "cut" => 137,
        "help" => 138,
        "menu" => 139,
        "f13" => 183,
        "f14" => 184,
        "f15" => 185,
        "f16" => 186,
        "f17" => 187,
        "f18" => 188,
        "f19" => 189,
        "f20" => 190,
        "f21" => 191,
        "f22" => 192,
        "f23" => 193,
        "f24" => 194,
        _ => return None,
    };
    Some(code)
}

fn parse_down_flag(ev: &Value, index: usize) -> Result<bool, String> {
    if let Some(b) = ev.get("down").and_then(Value::as_bool) {
        return Ok(b);
    }
    if let Some(v) = ev.get("value").and_then(Value::as_i64) {
        return Ok(v != 0);
    }
    Err(format!("events[{index}]: missing boolean 'down' or integer 'value'"))
}

fn parse_i32_field(ev: &Value, field: &str, index: usize) -> Result<i32, String> {
    let Some(raw) = ev.get(field).and_then(Value::as_i64) else {
        return Err(format!("events[{index}]: missing integer '{field}'"));
    };
    i32::try_from(raw).map_err(|_| format!("events[{index}]: '{field}' out of i32 range"))
}

fn parse_xy_axis(ev: &Value, index: usize) -> Result<u32, String> {
    if let Some(code) = ev.get("code").and_then(Value::as_u64) {
        return match code {
            0 | 1 => Ok(code as u32),
            _ => Err(format!("events[{index}]: invalid axis code {code} (expected 0 or 1)")),
        };
    }
    if let Some(axis) = ev.get("axis") {
        if let Some(n) = axis.as_u64() {
            return match n {
                0 | 1 => Ok(n as u32),
                _ => Err(format!("events[{index}]: invalid axis {n} (expected 0 or 1)")),
            };
        }
        if let Some(s) = axis.as_str() {
            return match s.trim().to_ascii_lowercase().as_str() {
                "x" => Ok(0),
                "y" => Ok(1),
                other => Err(format!("events[{index}]: invalid axis '{other}' (expected x or y)")),
            };
        }
    }
    Err(format!("events[{index}]: missing 'code' or 'axis'"))
}

fn parse_wheel_axis(ev: &Value, index: usize) -> Result<u32, String> {
    if let Some(code) = ev.get("code").and_then(Value::as_u64) {
        return match code {
            0 | 1 => Ok(code as u32),
            _ => Err(format!("events[{index}]: invalid wheel axis code {code} (expected 0 or 1)")),
        };
    }
    if let Some(axis) = ev.get("axis") {
        if let Some(n) = axis.as_u64() {
            return match n {
                0 | 1 => Ok(n as u32),
                _ => Err(format!("events[{index}]: invalid wheel axis {n} (expected 0 or 1)")),
            };
        }
        if let Some(s) = axis.as_str() {
            return match s.trim().to_ascii_lowercase().as_str() {
                "vertical" | "v" | "y" => Ok(0),
                "horizontal" | "h" | "x" => Ok(1),
                other => Err(format!("events[{index}]: invalid wheel axis '{other}'")),
            };
        }
    }
    Err(format!("events[{index}]: missing wheel 'code' or 'axis'"))
}

fn parse_button_code(ev: &Value, index: usize) -> Result<u32, String> {
    if let Some(raw) = ev.get("code").and_then(Value::as_u64) {
        let Ok(code) = u32::try_from(raw) else {
            return Err(format!("events[{index}]: button code {raw} out of range"));
        };
        return match code {
            0..=8 => Ok(code),
            EVDEV_BTN_LEFT => Ok(KOSM_BTN_LEFT),
            EVDEV_BTN_RIGHT => Ok(KOSM_BTN_RIGHT),
            EVDEV_BTN_MIDDLE => Ok(KOSM_BTN_MIDDLE),
            EVDEV_BTN_SIDE => Ok(KOSM_BTN_SIDE),
            EVDEV_BTN_EXTRA => Ok(KOSM_BTN_EXTRA),
            _ => Err(format!("events[{index}]: unknown button code {code}")),
        };
    }
    if let Some(name) = ev.get("button").and_then(Value::as_str) {
        return match name.trim().to_ascii_lowercase().as_str() {
            "left" => Ok(KOSM_BTN_LEFT),
            "middle" => Ok(KOSM_BTN_MIDDLE),
            "right" => Ok(KOSM_BTN_RIGHT),
            "wheel-up" | "wheel_up" => Ok(KOSM_BTN_WHEEL_UP),
            "wheel-down" | "wheel_down" => Ok(KOSM_BTN_WHEEL_DOWN),
            "side" | "back" => Ok(KOSM_BTN_SIDE),
            "extra" | "forward" => Ok(KOSM_BTN_EXTRA),
            "wheel-left" | "wheel_left" => Ok(KOSM_BTN_WHEEL_LEFT),
            "wheel-right" | "wheel_right" => Ok(KOSM_BTN_WHEEL_RIGHT),
            other => Err(format!("events[{index}]: unknown button '{other}'")),
        };
    }
    Err(format!("events[{index}]: missing 'code' or 'button'"))
}

/// Parse and validate `{"op": "send_input", "events": [...]}` into bounded [`VmmInputEvent`]s.
pub fn parse_send_input_events(req: &Value) -> Result<Vec<VmmInputEvent>, String> {
    let Some(arr) = req.get("events").and_then(Value::as_array) else {
        return Err("missing 'events' array".to_string());
    };
    if arr.len() > MAX_INPUT_EVENTS_PER_RPC {
        return Err(format!(
            "send_input exceeds maximum {MAX_INPUT_EVENTS_PER_RPC} events per request (got {})",
            arr.len()
        ));
    }

    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(kind) = item.get("kind").and_then(Value::as_str) else {
            return Err(format!("events[{idx}]: missing 'kind' string"));
        };
        match kind {
            "key" => {
                let code = if let Some(raw) = item.get("code").and_then(Value::as_u64) {
                    u16::try_from(raw).ok().filter(|&c| (1..=MAX_EVDEV_KEY).contains(&c)).ok_or_else(
                        || format!("events[{idx}]: key code {raw} out of range 1..={MAX_EVDEV_KEY}"),
                    )?
                } else if let Some(qcode) = item.get("qcode").and_then(Value::as_str) {
                    qcode_to_evdev(qcode).ok_or_else(|| format!("events[{idx}]: unknown qcode '{qcode}'"))?
                } else {
                    return Err(format!("events[{idx}]: key event requires 'code' or 'qcode'"));
                };
                let down = parse_down_flag(item, idx)?;
                out.push(VmmInputEvent::Key { code, down });
            }
            "btn" => {
                let code = parse_button_code(item, idx)?;
                let down = parse_down_flag(item, idx)?;
                out.push(VmmInputEvent::Button { code, down });
            }
            "rel" => {
                if item.get("dx").is_some() || item.get("dy").is_some() {
                    let dx = parse_i32_field(item, "dx", idx)?;
                    let dy = parse_i32_field(item, "dy", idx)?;
                    out.push(VmmInputEvent::Rel { axis: 0, value: dx });
                    out.push(VmmInputEvent::Rel { axis: 1, value: dy });
                } else {
                    let axis = parse_xy_axis(item, idx)?;
                    let value = parse_i32_field(item, "value", idx)?;
                    out.push(VmmInputEvent::Rel { axis, value });
                }
            }
            "abs" => {
                if item.get("x").is_some() || item.get("y").is_some() {
                    let x = parse_i32_field(item, "x", idx)?.clamp(0, 32767);
                    let y = parse_i32_field(item, "y", idx)?.clamp(0, 32767);
                    out.push(VmmInputEvent::Abs { axis: 0, value: x });
                    out.push(VmmInputEvent::Abs { axis: 1, value: y });
                } else {
                    let axis = parse_xy_axis(item, idx)?;
                    let value = parse_i32_field(item, "value", idx)?.clamp(0, 32767);
                    out.push(VmmInputEvent::Abs { axis, value });
                }
            }
            "wheel" => {
                let axis = parse_wheel_axis(item, idx)?;
                let value = parse_i32_field(item, "value", idx)?;
                out.push(VmmInputEvent::Wheel { axis, value });
            }
            "sync" => out.push(VmmInputEvent::Sync),
            other => return Err(format!("events[{idx}]: unknown input kind '{other}'")),
        }
    }
    Ok(out)
}
