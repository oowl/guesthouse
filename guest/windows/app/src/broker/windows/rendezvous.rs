//! Where the pipes' names are told: two keys of the registry that only SYSTEM and administrators can
//! write, so a name found there is the service's. The names are random and new each time, so no
//! program can have one of them first. The keys are volatile, and gone after a restart of Windows.

use super::super::pipe_name;
use super::sys::{Rules, narrow, wide};
use std::io::{Error, Result};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_CREATE_SUB_KEY, KEY_SET_VALUE, REG_CREATED_NEW_KEY,
    REG_OPEN_CREATE_OPTIONS, REG_OPTION_NON_VOLATILE, REG_OPTION_VOLATILE, REG_SAM_FLAGS, REG_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
};

const GUESTHOUSE: &str = r"SOFTWARE\Guesthouse";
const SESSION: &str = r"SOFTWARE\Guesthouse\Session";
const AGENT: &str = r"SOFTWARE\Guesthouse\Session\Agent";
const RUN: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
/// Users may read the session pipe's name, for their helpers, and not the control pipe's.
const SESSION_KEY_RULES: &str = "D:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)(A;CI;KR;;;BU)";
const AGENT_KEY_RULES: &str = "D:P(A;CI;KA;;;SY)(A;CI;KA;;;BA)";

#[link(name = "advapi32")]
unsafe extern "system" {
    // RtlGenRandom, by the name it has in the library.
    #[link_name = "SystemFunction036"]
    fn rtl_gen_random(buffer: *mut u8, length: u32) -> u8;
}

/// The bare names of the two pipes.
pub struct Names {
    pub session: String,
    pub control: String,
}

impl Names {
    /// New ones, or none at all when Windows gives no random bytes.
    pub fn new() -> Result<Self> {
        Ok(Self { session: pipe_name(random()?), control: pipe_name(random()?) })
    }

    /// Tells the names, once both pipes are there. Whatever was told before goes first.
    pub fn tell(&self) -> Result<()> {
        take_away()?;
        let told = self.write();
        if told.is_err() {
            let _ = take_away();
        }
        told
    }

    /// Each key is made with its rules on it, so there is no moment when a user can read the control
    /// pipe's name. The session pipe's comes last, as that is what helpers look for.
    fn write(&self) -> Result<()> {
        Key::make(GUESTHOUSE, None)?;
        let session = Key::make(SESSION, Some(SESSION_KEY_RULES))?;
        Key::make(AGENT, Some(AGENT_KEY_RULES))?.set("Control", &self.control)?;
        session.set("Pipe", &self.session)
    }

    /// Takes the names away, unless another service has told its own since.
    pub fn withdraw(&self) {
        if text_value(HKEY_LOCAL_MACHINE, SESSION, "Pipe").is_none_or(|told| told == self.session) {
            let _ = take_away();
        }
    }
}

/// The bare name of the control pipe, or nothing while no service has told one.
pub fn control_pipe() -> Option<String> {
    text_value(HKEY_LOCAL_MACHINE, AGENT, "Control")
}

/// What Windows starts at each sign-in as the session's helper.
pub fn helper_value() -> Option<String> {
    text_value(HKEY_LOCAL_MACHINE, RUN, "GuesthouseSession")
}

fn random() -> Result<[u8; 16]> {
    let mut bytes = [0; 16];
    // SAFETY: the call fills the buffer of the length given.
    let is_filled = unsafe { rtl_gen_random(bytes.as_mut_ptr(), 16) } != 0;
    if is_filled { Ok(bytes) } else { Err(Error::other("Windows gave no random bytes")) }
}

fn take_away() -> Result<()> {
    let path = wide(SESSION);
    // SAFETY: the path ends with a nul.
    match unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, path.as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        error => checked(error),
    }
}

fn checked(error: WIN32_ERROR) -> Result<()> {
    if error == ERROR_SUCCESS { Ok(()) } else { Err(Error::from_raw_os_error(error as i32)) }
}

struct Key(HKEY);

impl Key {
    /// Makes a key in the machine's part of the registry. One with rules is volatile, and has to be
    /// new: one that is there already may have other rules. Without rules it may be there.
    fn make(path: &str, rules: Option<&str>) -> Result<Self> {
        let rules = rules.map(Rules::new).transpose()?;
        let options = if rules.is_some() { REG_OPTION_VOLATILE } else { REG_OPTION_NON_VOLATILE };
        let (key, is_new) =
            Self::open(HKEY_LOCAL_MACHINE, path, rules.as_ref(), options, KEY_CREATE_SUB_KEY)?;
        if rules.is_some() && !is_new {
            return Err(Error::other("another program made the registry's key first"));
        }
        Ok(key)
    }

    fn open(
        root: HKEY,
        path: &str,
        rules: Option<&Rules>,
        options: REG_OPEN_CREATE_OPTIONS,
        more_access: REG_SAM_FLAGS,
    ) -> Result<(Self, bool)> {
        let path = wide(path);
        let attributes = rules.map(Rules::attributes);
        let mut key: HKEY = std::ptr::null_mut();
        let mut disposition = 0;
        // SAFETY: the path ends with a nul, and the rules live until after the call, which writes the
        // key and whether it is new.
        checked(unsafe {
            RegCreateKeyExW(
                root,
                path.as_ptr(),
                0,
                std::ptr::null(),
                options,
                KEY_SET_VALUE | more_access,
                attributes.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
                &mut key,
                &mut disposition,
            )
        })?;
        Ok((Self(key), disposition == REG_CREATED_NEW_KEY))
    }

    fn set(&self, name: &str, text: &str) -> Result<()> {
        self.set_units(name, &wide(text), REG_SZ)
    }

    fn set_units(&self, name: &str, units: &[u16], kind: u32) -> Result<()> {
        let name = wide(name);
        // SAFETY: the name ends with a nul, and the size is that of the units.
        checked(unsafe {
            RegSetValueExW(self.0, name.as_ptr(), 0, kind, units.as_ptr().cast(), size_of_val(units) as u32)
        })
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by this and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// A text value up to its nul, with the variables in it filled in; nothing for one that is missing or
/// isn't text.
fn text_value(root: HKEY, path: &str, name: &str) -> Option<String> {
    let (path, name) = (wide(path), wide(name));
    let mut text = vec![0u16; 1024];
    // A longer one says how long it is; it may have changed again by the next read.
    for _ in 0..4 {
        let mut size = size_of_val(&text[..]) as u32;
        // SAFETY: both names end with a nul, and the call writes no more than the size it is given.
        let error = unsafe {
            RegGetValueW(
                root,
                path.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                text.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match error {
            ERROR_SUCCESS => return Some(narrow(&text[..(size as usize / 2).min(text.len())])),
            ERROR_MORE_DATA => text = vec![0; (size as usize).div_ceil(2) + 256],
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_DWORD, REG_EXPAND_SZ};

    #[test]
    fn a_text_value_is_read_up_to_its_nul_with_its_variables() {
        let path = format!(r"Software\GuesthouseTest-{}", std::process::id());
        let (key, _) = Key::open(HKEY_CURRENT_USER, &path, None, REG_OPTION_VOLATILE, 0).unwrap();
        key.set("plain", r"C:\Zoë").unwrap();
        key.set_units("filled in", &wide(r"%SystemRoot%\x"), REG_EXPAND_SZ).unwrap();
        key.set_units("past its nul", &wide("one\0two"), REG_SZ).unwrap();
        key.set("long", &"x".repeat(5000)).unwrap();
        key.set_units("a number", &[7, 0], REG_DWORD).unwrap();
        let read = |name| text_value(HKEY_CURRENT_USER, &path, name);
        let values = ["plain", "filled in", "past its nul", "long", "a number", "missing"].map(read);
        let root = std::env::var("SystemRoot").unwrap();
        drop(key);
        let path = wide(&path);
        // SAFETY: the path ends with a nul; the key is this test's own.
        assert_eq!(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) }, ERROR_SUCCESS);
        let filled_in = format!(r"{root}\x");
        let long = "x".repeat(5000);
        assert_eq!(
            values.each_ref().map(Option::as_deref),
            [Some(r"C:\Zoë"), Some(filled_in.as_str()), Some("one"), Some(long.as_str()), None, None]
        );
    }

    #[test]
    fn the_names_are_new_each_time() {
        let (one, other) = (Names::new().unwrap(), Names::new().unwrap());
        assert_ne!(one.session, one.control);
        assert_ne!(one.session, other.session);
    }
}
