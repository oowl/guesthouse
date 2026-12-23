//! What the broker's Windows side shares: handles that close themselves, events, and rules for what it
//! makes.

use std::io::{Error, Result};
use std::time::Instant;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};

/// A handle, closed once with this. What uses one on several threads shares it, so it stays open, and
/// its number its own, until the last of them is done.
pub struct Owned(HANDLE);
// SAFETY: a kernel handle isn't tied to the thread that made it.
unsafe impl Send for Owned {}
// SAFETY: as above; Windows takes calls with one handle from several threads.
unsafe impl Sync for Owned {}

impl Owned {
    /// Takes over what a call gave back, or the error it left when that is no handle.
    pub fn new(handle: HANDLE) -> Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(Error::last_os_error());
        }
        Ok(Self(handle))
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is this one's alone, and is closed here only.
        unsafe { CloseHandle(self.0) };
    }
}

/// An event that stays set until a call that uses it takes it back.
pub struct Event(Owned);

impl Event {
    pub fn new() -> Result<Self> {
        // SAFETY: an unnamed event with default rules.
        Owned::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) }).map(Self)
    }

    pub fn raw(&self) -> HANDLE {
        self.0.raw()
    }

    pub fn set(&self) {
        // SAFETY: the event is open as long as `self`.
        unsafe { SetEvent(self.raw()) };
    }

    /// Whether it is set, waiting for that until then.
    pub fn is_set_by(&self, until: Instant) -> bool {
        // SAFETY: as in `set`.
        unsafe { WaitForSingleObject(self.raw(), milliseconds(Some(until))) == WAIT_OBJECT_0 }
    }

    pub fn is_set(&self) -> bool {
        self.is_set_by(Instant::now())
    }
}

/// What is left until then, as Windows' waits take it: never too short, and without end for none.
pub fn milliseconds(until: Option<Instant>) -> u32 {
    let Some(until) = until else { return INFINITE };
    let left = until.saturating_duration_since(Instant::now());
    u32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(INFINITE).min(INFINITE - 1)
}

/// The rules of a pipe or a key, from their text.
pub struct Rules(PSECURITY_DESCRIPTOR);

impl Rules {
    pub fn new(text: &str) -> Result<Self> {
        let text = wide(text);
        let mut rules: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: the text ends with a nul; the rules are written by the call and freed on drop.
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut rules,
                std::ptr::null_mut(),
            )
        };
        if made == 0 { Err(Error::last_os_error()) } else { Ok(Self(rules)) }
    }

    /// For a call that makes something with these rules, which no program started here inherits. Good
    /// as long as `self`.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Rules {
    fn drop(&mut self) {
        // SAFETY: Windows allocated them with LocalAlloc, and they are freed here only.
        unsafe { LocalFree(self.0) };
    }
}

/// Text as Windows takes it, with its nul.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Text up to its nul, or all of it.
pub fn narrow(text: &[u16]) -> String {
    let end = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

/// The text a nul ends at this address, or nothing for no address.
///
/// # Safety
/// The address is null, or is of text that ends with a nul and stays there during the call.
pub unsafe fn text_at(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: every unit up to the nul is the text's, as the caller promises.
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}
