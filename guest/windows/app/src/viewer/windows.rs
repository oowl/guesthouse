//! The viewer's helpers on Windows: each in a module of its own, with what they share here.

use super::{Link, hex, key_from};
use std::io::{ErrorKind, Read};
use std::net::{SocketAddr, TcpListener};
use std::time::Duration;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop,
};

mod app_windows;
mod clipboard;
mod files;
mod idle_input;
pub(crate) mod window_size;

#[link(name = "advapi32")]
unsafe extern "system" {
    #[link_name = "SystemFunction036"]
    fn rtl_gen_random(buffer: *mut u8, length: u32) -> u8;
}

const DESKTOP_READOBJECTS: u32 = 1;
const UOI_NAME: i32 = 2;
/// The most that is read of the input a key comes on.
const LONGEST_KEY: u64 = 4096;

/// Runs the helper by that name, as the session's helper started it; its exit code.
pub fn run(name: &str) -> i32 {
    match name {
        "clipboard" => clipboard::run(),
        "window-size" => window_size::run(),
        "files" => files::run(),
        "app-windows-serial" => app_windows::serial::run(),
        "app-windows" => app_windows::run(),
        "idle-input" => idle_input::run(),
        _ => 64,
    }
}

/// A nonce or a key: 16 bytes of Windows' random source in lowercase hex, or None when it gave none.
pub fn nonce() -> Option<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: the buffer is as long as the length given.
    let given = unsafe { rtl_gen_random(bytes.as_mut_ptr(), bytes.len() as u32) };
    (given != 0).then(|| hex(&bytes))
}

/// Listens on the address and serves one caller after another, each for up to `within` in all, once it
/// has shown that it has the key. It comes back, with the exit code, only when it can't listen.
pub fn serve(address: SocketAddr, key: &str, within: Duration, mut serve: impl FnMut(&mut Link)) -> i32 {
    let Ok(listener) = TcpListener::bind(address) else { return 1 };
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            // A caller that went before its turn is no fault of the listener's.
            Err(error)
                if matches!(error.kind(), ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) =>
            {
                continue;
            }
            Err(_) => return 1,
        };
        let Some(nonce) = nonce() else { continue };
        let mut link = Link::new(stream, within);
        if link.confirm_caller(key, &nonce) {
            serve(&mut link);
        }
    }
}

/// The key of this start, which the session's helper writes to our input before it closes it. Without
/// one a helper must not listen, as it couldn't tell who asks.
pub fn read_key() -> Option<String> {
    let mut input = Vec::new();
    std::io::stdin().take(LONGEST_KEY).read_to_end(&mut input).ok()?;
    key_from(&String::from_utf8_lossy(&input))
}

/// Whether the input is on the user's own desktop, and not on the secure one of a question by Windows
/// or of the lock screen.
fn has_users_desktop() -> bool {
    let mut name = [0u16; 256];
    let mut needed = 0u32;
    // SAFETY: the desktop is closed here; the name is read into a buffer of the size given.
    let is_read = unsafe {
        let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desktop.is_null() {
            return false;
        }
        let read = GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut needed,
        );
        CloseDesktop(desktop);
        read != 0
    };
    let end = name.iter().position(|&unit| unit == 0).unwrap_or(name.len());
    !is_read || String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("Default")
}
