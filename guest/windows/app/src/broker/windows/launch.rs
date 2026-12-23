//! Starting a session's helper, as Windows does at a sign-in: the same program, as the same user, on
//! the same desktop.

use super::super::{HelperCommand, helper_command};
use super::rendezvous::helper_value;
use super::sys::{Owned, wide};
use super::who::Token;
use std::io::{Error, Result};
use std::path::Path;
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION, STARTUPINFOW,
};

/// Starts the helper in a session and gives its process number, or why there is none.
pub fn start_helper(session: u32, folder: &Path) -> std::result::Result<u32, String> {
    let value = helper_value().ok_or("Windows has no Run value GuesthouseSession")?;
    let folder = folder.to_str().ok_or("the service's own folder has no readable name")?;
    let command = helper_command(&value, folder)?;
    if !Path::new(&command.program).is_file() {
        return Err("the program of the Run value GuesthouseSession is missing".to_owned());
    }
    let user = Token::of_session(session).map_err(|error| format!("Windows gave no user for it: {error}"))?;
    start_as(&user, &command, folder).map_err(|error| format!("its helper didn't start: {error}"))
}

/// A user's own variables. Without them the helper would have SYSTEM's.
struct Environment(*mut std::ffi::c_void);

impl Environment {
    fn of(user: &Token) -> Result<Self> {
        let mut block = std::ptr::null_mut();
        // SAFETY: the token is open, and the block is written by the call and freed on drop.
        let made = unsafe { CreateEnvironmentBlock(&mut block, user.raw(), 0) };
        if made == 0 { Err(Error::last_os_error()) } else { Ok(Self(block)) }
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        // SAFETY: the block is this one's and is freed once.
        unsafe { DestroyEnvironmentBlock(self.0) };
    }
}

fn start_as(user: &Token, command: &HelperCommand, folder: &str) -> Result<u32> {
    let environment = Environment::of(user)?;
    let (program, mut line) = (wide(&command.program), wide(&command.line));
    let (folder, mut desktop) = (wide(folder), wide(r"winsta0\default"));
    // SAFETY: both are plain data, and all of them zero is their empty state.
    let (mut startup, mut made): (STARTUPINFOW, PROCESS_INFORMATION) = unsafe { std::mem::zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    startup.lpDesktop = desktop.as_mut_ptr();
    // SAFETY: every text ends with a nul and lives until after the call, as the environment does. It
    // inherits no handles.
    let started = unsafe {
        CreateProcessAsUserW(
            user.raw(),
            program.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT,
            environment.0,
            folder.as_ptr(),
            &startup,
            &mut made,
        )
    };
    if started == 0 {
        return Err(Error::last_os_error());
    }
    // Both are closed here: the helper is known by its connection from now on.
    let _handles = (Owned::new(made.hProcess), Owned::new(made.hThread));
    Ok(made.dwProcessId)
}
