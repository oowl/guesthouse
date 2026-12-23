//! This end of one of the service's pipes: the helper's, for as long as the service runs, and
//! in-session's, for one request.

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
    ERROR_PIPE_NOT_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA, OPEN_EXISTING,
    READ_CONTROL, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects};

/// What this end asks for. "Generic write" would be refused: on a pipe it takes in the right to make
/// another instance of it, which the service keeps to itself.
const ACCESS: u32 = FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
// The rights the service's rules give, and none besides.
const _: () = assert!(ACCESS == 0x0012_0083);
const USUAL_WAIT: Duration = Duration::from_secs(2);
/// A long line is written in pieces of this many bytes.
const PIECE: usize = 64 * 1024;

/// A pipe that one thread reads while others write.
pub struct SessionPipe {
    /// Taken out by `close`. A read or write under way holds on to it, so that the handle isn't
    /// closed, and its number given to something else, while a call has it.
    pipe: Mutex<Option<Arc<OwnedHandle>>>,
    /// Set by `close`: ends every wait.
    closed: OwnedHandle,
    /// One line at a time.
    sending: Mutex<()>,
}

impl SessionPipe {
    /// The pipe, if there is one and `owner`, a SID, owns it.
    pub fn open(path: &str, owner: &str) -> Option<Self> {
        Self::open_within(path, owner, USUAL_WAIT)
    }

    /// The same, waiting up to `wait` where all of the pipe's instances are taken.
    ///
    /// Another program could have made a pipe of this name. So the owner is asked for before a byte is
    /// written, and the pipe's maker may learn who this is and not act as it.
    pub fn open_within(path: &str, owner: &str, wait: Duration) -> Option<Self> {
        let pipe = connect(path, Instant::now() + wait)?;
        if owner_of(&pipe).as_deref() != Some(owner) {
            return None;
        }
        Some(Self { pipe: Mutex::new(Some(Arc::new(pipe))), closed: event()?, sending: Mutex::new(()) })
    }

    /// Reads what there is, after waiting for some; 0 once the other end has gone.
    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let length = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        loop {
            // SAFETY: the buffer is at least that long and lives until the call is over, which
            // `transfer` waits for.
            let read = self.transfer(|pipe, overlapped| unsafe {
                ReadFile(pipe, buffer.as_mut_ptr(), length, null_mut(), overlapped)
            });
            match read {
                // A write of nothing at the other end comes as a read of nothing.
                Ok(0) => {}
                Ok(count) => return Ok(count),
                Err(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA) => return Ok(0),
                Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
            }
        }
    }

    /// Writes the line and its end; whether all of it went. The pipe is closed where it didn't, as the
    /// next line would go on in the middle of this one.
    pub fn send(&self, line: &str) -> bool {
        let line = [line.as_bytes(), b"\n"].concat();
        let _turn = self.sending.lock().unwrap_or_else(PoisonError::into_inner);
        let is_sent = line.chunks(PIECE).all(|piece| self.write(piece));
        if !is_sent {
            self.close();
        }
        is_sent
    }

    fn write(&self, mut rest: &[u8]) -> bool {
        while !rest.is_empty() {
            // SAFETY: the bytes live until the call is over, which `transfer` waits for.
            let written = self.transfer(|pipe, overlapped| unsafe {
                WriteFile(pipe, rest.as_ptr(), rest.len() as u32, null_mut(), overlapped)
            });
            match written {
                Ok(count) if count > 0 => rest = &rest[count..],
                _ => return false,
            }
        }
        true
    }

    /// Closes this end, from any thread and as often as one likes. A read or write under way ends.
    pub fn close(&self) {
        // SAFETY: the event is this struct's own.
        unsafe { SetEvent(self.closed.as_raw_handle()) };
        // The handle is closed here, or by the last call that still has it.
        self.pipe.lock().unwrap_or_else(PoisonError::into_inner).take();
    }

    /// Starts a read or write and waits until it is over or the pipe is closed: how many bytes went,
    /// or Windows' error. Whatever `start` hands to Windows is free again when this returns.
    fn transfer(&self, start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32) -> Result<usize, u32> {
        let pipe = self.pipe.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let pipe = pipe.ok_or(ERROR_OPERATION_ABORTED)?;
        let handle = pipe.as_raw_handle();
        let done = event().ok_or_else(last_error)?;
        let mut overlapped = OVERLAPPED { hEvent: done.as_raw_handle(), ..Default::default() };
        // Windows writes to it until the call is over, so it is only reached through this.
        let overlapped = &raw mut overlapped;
        if start(handle, overlapped) == 0 {
            let error = last_error();
            if error != ERROR_IO_PENDING {
                return Err(error);
            }
        }
        let either = [done.as_raw_handle(), self.closed.as_raw_handle()];
        let mut count = 0;
        // SAFETY: the handles are open here. The call that was started is over once GetOverlappedResult,
        // which is told to wait, comes back, so the struct and the buffer outlive it.
        unsafe {
            if WaitForMultipleObjects(2, either.as_ptr(), 0, INFINITE) != WAIT_OBJECT_0 {
                CancelIoEx(handle, overlapped);
            }
            if GetOverlappedResult(handle, overlapped, &mut count, 1) == 0 {
                return Err(last_error());
            }
        }
        Ok(count as usize)
    }
}

fn last_error() -> u32 {
    // SAFETY: it only reads this thread's last error.
    unsafe { GetLastError() }
}

/// An event that stays set.
fn event() -> Option<OwnedHandle> {
    // SAFETY: plain values; a handle that isn't null is this one's to close.
    unsafe {
        let event = CreateEventW(null(), 1, 0, null());
        (!event.is_null()).then(|| OwnedHandle::from_raw_handle(event))
    }
}

/// Connects to an instance of the pipe that is free by then. No such pipe is an answer at once.
fn connect(path: &str, until: Instant) -> Option<OwnedHandle> {
    let path = super::wide(path);
    loop {
        // SAFETY: the path ends with a nul, and a valid handle is this one's to close.
        unsafe {
            let pipe = CreateFileW(
                path.as_ptr(),
                ACCESS,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            );
            if pipe != INVALID_HANDLE_VALUE {
                return Some(OwnedHandle::from_raw_handle(pipe));
            }
        }
        if last_error() != ERROR_PIPE_BUSY {
            return None;
        }
        // 0 would stand for the pipe's own time. Another client may take the instance that came free
        // first, and then this one waits again for what is left.
        let left = until.saturating_duration_since(Instant::now()).as_millis();
        let left = u32::try_from(left).unwrap_or(u32::MAX - 1);
        // SAFETY: the path ends with a nul.
        if left == 0 || unsafe { WaitNamedPipeW(path.as_ptr(), left) } == 0 {
            return None;
        }
    }
}

/// The SID of the pipe's owner, as text.
fn owner_of(pipe: &OwnedHandle) -> Option<String> {
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the handle is open; the owner lies in the descriptor, which is freed after its last use.
    unsafe {
        let error = GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if error != 0 {
            return None;
        }
        let text = sid_text(owner);
        LocalFree(descriptor);
        text
    }
}

/// A SID as text, like S-1-5-18.
///
/// # Safety
/// `sid` is null or a SID that Windows gave.
pub(super) unsafe fn sid_text(sid: PSID) -> Option<String> {
    let mut text: *mut u16 = null_mut();
    // SAFETY: the SID is as promised, and the text Windows allocates ends with a nul and is freed here.
    unsafe {
        if sid.is_null() || ConvertSidToStringSidW(sid, &mut text) == 0 {
            return None;
        }
        let length = (0..).take_while(|&at| *text.add(at) != 0).count();
        let said = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast::<c_void>());
        Some(said)
    }
}

#[cfg(test)]
pub(super) mod tests;
