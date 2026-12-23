//! The helper on Windows: one for each account in a session, started at sign-in or by the service, with
//! the user's ordinary rights and no window. It looks for the service's pipe and does what comes from it.

use super::{Command, LONGEST_COMMAND, Lines, command, done, hello, pipe_path, wait_after};
use crate::broker::SYSTEM_SID;
use crate::controller;
use pipe::SessionPipe;
use programs::Programs;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, OpenProcessToken};

pub(crate) mod pipe;
mod programs;

/// Where the service writes its pipe's name. Only SYSTEM and administrators can write there, so a name
/// found there is the service's.
const KEY: &str = r"SOFTWARE\Guesthouse\Session";
const VALUE: &str = "Pipe";
/// How long the answer to `quit` may take to go: guest-tools.ps1 waits 5 s for this process to end.
const LAST_ANSWER: Duration = Duration::from_secs(1);

/// Runs the helper until the service has it quit; its exit code.
pub fn run(args: &[String]) -> i32 {
    if !args.is_empty() {
        return 64;
    }
    // A PC, and no machine of Guesthouse's. Where Windows doesn't say, the service will.
    if controller::here() == Some(false) {
        return 0;
    }
    let Some(account) = own_account() else { return 1 };
    // Held until this process ends. Windows and the service may both have started one.
    let _one = match one_a_session(&account) {
        Ok(Some(handle)) => handle,
        Ok(None) => return 0,
        Err(()) => return 1,
    };
    let programs = Arc::new(Programs::new());
    let (mut been_connected, mut tries) = (false, 0u32);
    loop {
        if let Some(pipe) = find_pipe()
            && pipe.send(hello(been_connected))
        {
            (been_connected, tries) = (true, 0);
            if serve(&Arc::new(pipe), &programs) == Ended::Quit {
                programs.end_all();
                return 0;
            }
        }
        tries = tries.saturating_add(1);
        thread::sleep(wait_after(tries));
    }
}

/// Holds the name that one process in this session can have for `sid`: the handle to keep open for as
/// long as this one runs, or None when another has it. An error when Windows didn't make it.
pub(crate) fn one_a_session(sid: &str) -> Result<Option<HANDLE>, ()> {
    let name = wide(&format!(r"Local\GuesthouseSession-{sid}"));
    // SAFETY: the name ends with a nul. The last error is read before another call can set it, and a
    // handle that isn't given back is closed here, once.
    unsafe {
        let mutex = CreateMutexW(null(), 0, name.as_ptr());
        let is_there = GetLastError() == ERROR_ALREADY_EXISTS;
        if mutex.is_null() {
            return Err(());
        }
        if is_there {
            CloseHandle(mutex);
            return Ok(None);
        }
        Ok(Some(mutex))
    }
}

/// The SID of the account this runs as.
fn own_account() -> Option<String> {
    // In u64s, as the struct at its start holds a pointer. The longest SID is 68 bytes.
    let mut user = [0u64; 32];
    let mut length = 0;
    // SAFETY: the token is closed when it goes. The buffer is as long as said, and the SID in it is read
    // while it lives.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let token = OwnedHandle::from_raw_handle(token);
        let buffer = user.as_mut_ptr();
        let size = size_of_val(&user) as u32;
        if GetTokenInformation(token.as_raw_handle(), TokenUser, buffer.cast(), size, &mut length) == 0 {
            return None;
        }
        pipe::sid_text((*buffer.cast::<TOKEN_USER>()).User.Sid)
    }
}

/// The service's pipe, where it is there and is the service's. Its name is new at each start of the
/// service.
fn find_pipe() -> Option<SessionPipe> {
    SessionPipe::open(&pipe_path(&pipe_name()?)?, SYSTEM_SID)
}

fn pipe_name() -> Option<String> {
    let mut name = [0u16; 128];
    let mut size = size_of_val(&name) as u32;
    // SAFETY: the texts end with a nul, and the buffer is as long as said. Windows ends the value with a
    // nul too, and gives an error for one that doesn't fit.
    let error = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(KEY).as_ptr(),
            wide(VALUE).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            name.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let end = name.iter().position(|&unit| unit == 0)?;
    (error == 0).then(|| String::from_utf16_lossy(&name[..end]))
}

#[derive(PartialEq, Eq)]
enum Ended {
    /// The service went, or said what can't be read on from. It may come back.
    Gone,
    Quit,
}

/// Does what the service sends until it goes. What was started then goes on, and is known by its name
/// on the next connection.
fn serve(pipe: &Arc<SessionPipe>, programs: &Arc<Programs>) -> Ended {
    let mut lines = Lines::default();
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(count @ 1..) = pipe.read(&mut buffer) {
        lines.add(&buffer[..count]);
        loop {
            match lines.next(LONGEST_COMMAND) {
                Ok(Some(line)) => {
                    if act(&line, pipe, programs) {
                        return Ended::Quit;
                    }
                }
                Ok(None) => break,
                Err(()) => {
                    pipe.close();
                    return Ended::Gone;
                }
            }
        }
    }
    // Commands still at work have the pipe too. Their answers have nowhere to go now.
    pipe.close();
    Ended::Gone
}

/// Does what a line asks, on a thread of its own as it may take time. Whether it was `quit`: that is
/// only answered here, and left to the caller to do.
fn act(line: &str, pipe: &Arc<SessionPipe>, programs: &Arc<Programs>) -> bool {
    let Some((id, command)) = command(line) else { return false };
    let answer = {
        let (id, pipe) = (id.to_owned(), pipe.clone());
        move |code: i32, output: &str| {
            pipe.send(&done(&id, code, output));
        }
    };
    match command {
        Command::Run { most, program } => {
            let programs = programs.clone();
            aside(move || {
                let (code, output) = programs.run(&program, most);
                answer(code, &output);
            });
        }
        Command::Start { name, program } => programs.start(&name, program, answer),
        Command::Stop { name, grace } => programs.stop(&name, grace, answer),
        Command::Wrong(why) => {
            aside(move || answer(-1, why));
        }
        Command::Quit => {
            // On a thread too: a service that reads no more must not keep this from ending.
            let (sent, is_sent) = mpsc::channel();
            aside(move || {
                answer(0, "quitting");
                let _ = sent.send(());
            });
            let _ = is_sent.recv_timeout(LAST_ANSWER);
            return true;
        }
    }
    false
}

/// Does it on a thread of its own. Where Windows gives none it isn't done, and the service hears
/// nothing, as from a helper that has gone.
fn aside(work: impl FnOnce() + Send + 'static) -> bool {
    thread::Builder::new().spawn(work).is_ok()
}

/// The text as Windows takes it, with a nul at its end.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests;
