//! The service's end of a pipe. Every call on it can be given a deadline and be called off from
//! another thread, and is over, its buffer free again, before it gives back.

use super::super::lines::Source;
use super::super::link::{Sent, Wire};
use super::sys::{Event, Owned, Rules, milliseconds, wide};
use std::io::{Error, ErrorKind, Result};
use std::sync::mpsc::channel;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile,
    WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientSessionId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::WaitForMultipleObjects;

/// A helper's own, `IU` being whoever is signed in at the machine: they may read and write, and not
/// make an instance of the pipe, which is the right to append.
pub const SESSION_RULES: &str = "O:SYG:SYD:P(A;;GA;;;SY)(A;;0x12008b;;;IU)";
pub const CONTROL_RULES: &str = "O:SYG:SYD:P(A;;GA;;;SY)";

const BUFFER_BYTES: u32 = 64 * 1024;
/// How long a line has to go out once it has begun.
const LINE_OUT: Duration = Duration::from_secs(10);

/// One instance of a pipe, and the client on it once there is one.
pub struct Pipe {
    handle: Owned,
    closed: Event,
    /// Each for the one call of its kind that is under way.
    reading: Mutex<Event>,
    writing: Mutex<Event>,
    /// Whether a line is on its way, for which the next one waits.
    is_sending: Mutex<bool>,
    sent: Condvar,
}

impl Pipe {
    /// Makes an instance of the pipe. The first is made only if nobody has the name.
    pub fn create(name: &str, rules: &str, is_first: bool) -> Result<Self> {
        let path = wide(&format!(r"\\.\pipe\{name}"));
        let rules = Rules::new(rules)?;
        let attributes = rules.attributes();
        let first = if is_first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        // SAFETY: the path ends with a nul, and the rules live until after the call.
        let handle = Owned::new(unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | first,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                BUFFER_BYTES,
                BUFFER_BYTES,
                0,
                &attributes,
            )
        })?;
        Ok(Self {
            handle,
            closed: Event::new()?,
            reading: Mutex::new(Event::new()?),
            writing: Mutex::new(Event::new()?),
            is_sending: Mutex::new(false),
            sent: Condvar::new(),
        })
    }

    pub fn raw(&self) -> HANDLE {
        self.handle.raw()
    }

    /// Waits for a client; false when `stop` came first.
    pub fn wait_for_client(&self, stop: &Event) -> Result<bool> {
        let done = self.call(&self.reading, stop, None, |overlapped| {
            // SAFETY: the OVERLAPPED is good until `call` has seen this end.
            unsafe { ConnectNamedPipe(self.raw(), overlapped) }
        });
        match done {
            Ok(_) => Ok(true),
            // One that came before the call, and one that has gone again already.
            Err(error) if is_error(&error, ERROR_PIPE_CONNECTED) || is_error(&error, ERROR_NO_DATA) => {
                Ok(true)
            }
            Err(error) if error.kind() == ErrorKind::ConnectionAborted => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The session Windows has the client in.
    pub fn client_session(&self) -> Result<u32> {
        let mut session = 0;
        // SAFETY: the pipe is open, and the number is written during the call.
        let known = unsafe { GetNamedPipeClientSessionId(self.raw(), &mut session) };
        if known == 0 { Err(Error::last_os_error()) } else { Ok(session) }
    }

    /// Lets the client read all there is, for so long at most. A pipe that closes sooner throws away
    /// what wasn't read. Windows' own wait for this has no deadline, so it has a thread of its own,
    /// and a client that doesn't read is cut off, which ends that wait.
    pub fn let_read(&self, most: Duration) {
        let (done, is_done) = channel();
        std::thread::scope(|scope| {
            let flushing = std::thread::Builder::new().spawn_scoped(scope, move || {
                // SAFETY: the pipe is open until the scope ends, which is after this.
                unsafe { FlushFileBuffers(self.raw()) };
                let _ = done.send(());
            });
            if flushing.is_ok() && is_done.recv_timeout(most).is_err() {
                // SAFETY: as above; no other call is under way on this pipe.
                unsafe {
                    DisconnectNamedPipe(self.raw());
                    CancelIoEx(self.raw(), std::ptr::null());
                }
            }
        });
    }

    fn write(&self, piece: &[u8], until: Instant) -> Result<usize> {
        self.call(&self.writing, &self.closed, Some(until), |overlapped| {
            // SAFETY: the piece and the OVERLAPPED are good until `call` has seen this end.
            unsafe {
                WriteFile(self.raw(), piece.as_ptr(), piece.len() as u32, std::ptr::null_mut(), overlapped)
            }
        })
    }

    /// Starts a call and waits for its end, calling it off at the deadline or once `stop` is set. It
    /// has ended when this gives back, one way or the other. A call that was done before it could be
    /// called off counts as done.
    fn call(
        &self,
        event: &Mutex<Event>,
        stop: &Event,
        until: Option<Instant>,
        start: impl FnOnce(*mut OVERLAPPED) -> i32,
    ) -> Result<usize> {
        let event = event.lock().unwrap_or_else(PoisonError::into_inner);
        let stopped = || Error::from(ErrorKind::ConnectionAborted);
        if stop.is_set() {
            return Err(stopped());
        }
        // SAFETY: OVERLAPPED is plain data, and all of it zero is its empty state.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.raw();
        let overlapped = &raw mut overlapped;
        if start(overlapped) == 0 {
            let error = Error::last_os_error();
            if !is_error(&error, ERROR_IO_PENDING) {
                return Err(error);
            }
        }
        let events = [event.raw(), stop.raw()];
        let mut count = 0;
        // SAFETY: both events and the pipe are open. The OVERLAPPED is the call's just started, and the
        // last wait here is for its end, so Windows is done with it and the buffer after that.
        let (woke, is_done) = unsafe {
            let woke = WaitForMultipleObjects(2, events.as_ptr(), 0, milliseconds(until));
            if woke != WAIT_OBJECT_0 {
                CancelIoEx(self.raw(), overlapped);
            }
            (woke, GetOverlappedResult(self.raw(), overlapped, &mut count, 1) != 0)
        };
        match woke {
            _ if is_done => Ok(count as usize),
            WAIT_OBJECT_0 => Err(Error::last_os_error()),
            _ if stop.is_set() => Err(stopped()),
            _ => Err(ErrorKind::TimedOut.into()),
        }
    }

    fn send_whole(&self, line: &[u8]) -> Sent {
        let until = Instant::now() + LINE_OUT;
        let mut at = 0;
        while at < line.len() {
            let piece = &line[at..line.len().min(at + BUFFER_BYTES as usize)];
            match self.write(piece, until) {
                Ok(count) => at += count,
                Err(error) => {
                    self.close();
                    // Windows' word for a write that was not begun, as the other end had gone.
                    let is_gone = at == 0 && is_error(&error, ERROR_NO_DATA);
                    return if is_gone { Sent::Gone } else { Sent::Cut };
                }
            }
        }
        Sent::Whole
    }
}

impl Source for Pipe {
    fn read(&self, buffer: &mut [u8], until: Option<Instant>) -> Result<usize> {
        let length = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        let start = buffer.as_mut_ptr();
        self.call(&self.reading, &self.closed, until, |overlapped| {
            // SAFETY: the buffer and the OVERLAPPED are good until `call` has seen this end.
            unsafe { ReadFile(self.raw(), start, length, std::ptr::null_mut(), overlapped) }
        })
    }
}

impl Wire for Pipe {
    fn send(&self, line: &str, begin_by: Instant) -> Sent {
        let is_sending = self.is_sending.lock().unwrap_or_else(PoisonError::into_inner);
        let wait = begin_by.saturating_duration_since(Instant::now());
        let (mut is_sending, waited) =
            self.sent.wait_timeout_while(is_sending, wait, |is| *is).unwrap_or_else(PoisonError::into_inner);
        if self.closed.is_set() {
            return Sent::Gone;
        }
        if waited.timed_out() || Instant::now() >= begin_by {
            return Sent::Late;
        }
        *is_sending = true;
        drop(is_sending);
        let sent = self.send_whole(&[line.as_bytes(), b"\n"].concat());
        *self.is_sending.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.sent.notify_all();
        sent
    }

    fn close(&self) {
        self.closed.set();
    }
}

fn is_error(error: &Error, code: u32) -> bool {
    error.raw_os_error() == Some(code as i32)
}

#[cfg(test)]
mod tests;
