//! The agent's process, and the job object that ends it when the service goes.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null;
use std::time::Duration;
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, GetExitCodeProcess, PROCESS_INFORMATION, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetErrorMode(mode: u32) -> u32;
}
/// No message box for a program with a part missing: the start fails, or the program ends.
const SEM_FAILCRITICALERRORS: u32 = 1;

/// Ends the processes it holds once it is dropped, or once this process is gone, however that went.
/// What those processes start is not held: an installer the host started goes on when the service is
/// replaced.
pub struct Job(OwnedHandle);

impl Job {
    pub fn new() -> io::Result<Self> {
        // SAFETY: a job with no name and no rules of its own, whose handle no child inherits.
        let job = Self(owned(unsafe { CreateJobObjectW(null(), null()) })?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        // SAFETY: the structure is the one this class of information has, with its own size.
        done(unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        })?;
        Ok(job)
    }

    pub fn hold(&self, process: &Process) -> io::Result<()> {
        // SAFETY: both handles are open for as long as their owners live.
        done(unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process.handle()) })
    }
}

pub struct Process {
    handle: OwnedHandle,
    pub id: u32,
}

impl Process {
    /// Starts exactly this file, with no window, in this folder. It inherits no handle: one of the
    /// broker's pipes, open at that moment, would otherwise stay open for as long as the agent runs.
    pub fn start(file: &Path, words: &str, folder: &Path) -> io::Result<Self> {
        let mut line: Vec<u16> = [u16::from(b'"')].into();
        line.extend(file.as_os_str().encode_wide());
        line.extend(format!("\" {words}").encode_utf16().chain([0]));
        let (file, folder) = (wide(file.as_os_str()), wide(folder.as_os_str()));
        let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
        let mut made = PROCESS_INFORMATION::default();
        // The new process takes this over. Without it a damaged program could wait at a message no one
        // sees and count as running. It is only for the agent, so it is put back at once: the users'
        // helpers, which the broker starts, are to have their messages.
        // SAFETY: the call sets a number of this process's.
        let before = unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) };
        // SAFETY: the texts end in a NUL and outlive the call, and the line is ours to write to.
        let started = done(unsafe {
            CreateProcessW(
                file.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW,
                null(),
                folder.as_ptr(),
                &startup,
                &mut made,
            )
        });
        // SAFETY: as above.
        unsafe { SetErrorMode(before) };
        started?;
        // SAFETY: Windows gave both handles to us; the thread's is closed at once.
        let (handle, _thread) = unsafe {
            (OwnedHandle::from_raw_handle(made.hProcess), OwnedHandle::from_raw_handle(made.hThread))
        };
        Ok(Self { handle, id: made.dwProcessId })
    }

    /// Open for as long as this is. Windows signals it when the process ends.
    pub fn handle(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }

    /// The code it ended with, or `None` while it runs.
    pub fn ended(&self) -> Option<i32> {
        if !self.is_gone(Duration::ZERO) {
            return None;
        }
        let mut code = 0;
        // SAFETY: the handle is open, and the number written to is ours.
        let read = unsafe { GetExitCodeProcess(self.handle(), &mut code) };
        Some(if read == 0 { -1 } else { code as i32 })
    }

    /// Ends it and waits for it to be gone.
    pub fn end(&self, within: Duration) -> io::Result<()> {
        // SAFETY: the handle is open.
        let ended = done(unsafe { TerminateProcess(self.handle(), 1) });
        // One that has just ended by itself can't be ended, and is gone all the same.
        if self.is_gone(within) {
            return Ok(());
        }
        ended.and(Err(io::ErrorKind::TimedOut.into()))
    }

    fn is_gone(&self, within: Duration) -> bool {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(self.handle(), within.as_millis() as u32) == WAIT_OBJECT_0 }
    }
}

/// A handle Windows made, or why it made none.
pub fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the callers pass a handle they were just given, which nothing else closes.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// What a call that gives 0 for a failure came to.
fn done(answer: i32) -> io::Result<()> {
    if answer == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}
