//! What the helper runs: PowerShell with the arguments the service sent, or this program itself for a
//! script that is built in.
//!
//! What a program is given to read may be a key, so it goes on the program's input alone: any program
//! of the user's can read a command line.

use super::aside;
use crate::helper::{Program, reason, told};
use crate::viewer::builtin;
use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Globalization::{CP_ACP, CP_OEMCP, MultiByteToWideChar, WideCharToMultiByte};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};

/// How long one that was ended may take to be gone. The next of its name needs its port.
const GOING: Duration = Duration::from_secs(2);
/// How long the rest of what a program wrote is waited for once it has ended, as one it left running may
/// have its output open. With this a `run` is over inside the 5 s the service waits past its time.
const REST: Duration = Duration::from_secs(3);
/// The most that is kept of either output, in bytes. Errors come as XML, which is longer than what is
/// made of it.
const MOST_KEPT: usize = 8 << 20;

/// Something to do with the program of one name, once what was asked before is done.
type Turn = Box<dyn FnOnce(&mut Option<Child>) + Send>;

/// All that the helper has running.
pub struct Programs {
    /// Ends what is in it when its last handle is closed, which Windows does however this process ends.
    /// Without one from Windows, programs are started all the same.
    job: Option<OwnedHandle>,
    /// What takes the arguments of all that isn't built in: Windows PowerShell, but in the tests.
    shell: PathBuf,
    /// A thread for each name, which has that name's program and does what is asked in the order it was
    /// asked. So a `stop` that comes right behind a `start` ends what that starts.
    named: Mutex<HashMap<String, Sender<Turn>>>,
}

impl Programs {
    pub fn new() -> Self {
        Self::with_shell(system_folder().join(r"WindowsPowerShell\v1.0\powershell.exe"))
    }

    fn with_shell(shell: PathBuf) -> Self {
        Programs { job: new_job(), shell, named: Mutex::default() }
    }

    /// Runs it to its end, for up to `most`: its exit code and what it wrote. One that isn't done by then
    /// is ended, and its code is -1.
    pub fn run(&self, program: &Program, most: Duration) -> (i32, String) {
        let until = Instant::now() + most;
        let mut child = match self.spawn(program, Stdio::piped) {
            Ok(child) => child,
            Err(error) => return (-1, reason(&error)),
        };
        // Both at once, as a program waits when either is full.
        let output = Written::of(child.stdout.take());
        let errors = Written::of(child.stderr.take());
        let code = if has_ended(&child, until.saturating_duration_since(Instant::now())) {
            child.try_wait().ok().flatten().and_then(|status| status.code())
        } else {
            let _ = child.kill();
            None
        };
        let until = Instant::now() + REST;
        let (output, errors) = (output.kept(until), errors.kept(until));
        (code.unwrap_or(-1), told(&from_console(&output), &from_console(&errors)))
    }

    /// Starts one that goes on, once the one of that name has ended, and answers with its process number.
    pub fn start(
        self: &Arc<Self>,
        name: &str,
        program: Program,
        answer: impl FnOnce(i32, &str) + Send + 'static,
    ) {
        let programs = self.clone();
        self.in_turn(name, move |running| {
            if let Some(before) = running.take() {
                end(before);
            }
            match programs.spawn(&program, Stdio::null) {
                Ok(child) => {
                    let number = child.id() as i32;
                    *running = Some(child);
                    answer(number, "started");
                }
                Err(error) => answer(-1, &reason(&error)),
            }
        });
    }

    /// Ends the one of that name, which has `grace` to end by itself, and answers whether one ran.
    pub fn stop(&self, name: &str, grace: Duration, answer: impl FnOnce(i32, &str) + Send + 'static) {
        self.in_turn(name, move |running| {
            let was_running = match running.take() {
                Some(child) if !has_ended(&child, Duration::ZERO) => {
                    if !has_ended(&child, grace) {
                        end(child);
                    }
                    true
                }
                _ => false,
            };
            answer(0, if was_running { "stopped" } else { "not running" });
        });
    }

    /// Ends all of it, and waits a moment until it is gone.
    pub fn end_all(&self) {
        if let Some(job) = &self.job {
            // SAFETY: the job is this struct's own.
            unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
        }
        // Those that Windows gave no job for, and any that was only just starting.
        let names: Vec<String> = self.names().keys().cloned().collect();
        let (ending, ended) = mpsc::channel::<()>();
        for name in names {
            let ending = ending.clone();
            self.in_turn(&name, move |running| {
                if let Some(child) = running.take() {
                    end(child);
                }
                drop(ending);
            });
        }
        drop(ending);
        // Nothing is ever sent: it is over when the last of them has let go of its end.
        let _ = ended.recv_timeout(GOING);
    }

    fn names(&self) -> std::sync::MutexGuard<'_, HashMap<String, Sender<Turn>>> {
        self.named.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn in_turn(&self, name: &str, turn: impl FnOnce(&mut Option<Child>) + Send + 'static) {
        let mut names = self.names();
        let turn: Turn = Box::new(turn);
        let turn = match names.get(name) {
            Some(thread) => match thread.send(turn) {
                Ok(()) => return,
                // Its thread is gone, which only a fault in it can do.
                Err(mpsc::SendError(turn)) => turn,
            },
            None => turn,
        };
        let (send, turns) = mpsc::channel::<Turn>();
        let _ = send.send(turn);
        let is_there = aside(move || {
            let mut running = None;
            for turn in turns {
                turn(&mut running);
            }
        });
        if is_there {
            names.insert(name.to_owned(), send);
        }
    }

    /// Starts it with no window and with no shell between, as others look for this very process and for
    /// this helper as its parent.
    fn spawn(&self, program: &Program, outputs: fn() -> Stdio) -> io::Result<Child> {
        let own = std::env::current_exe()?;
        let mut command = match builtin(&program.arguments) {
            Some(name) => {
                let mut command = Command::new(&own);
                command.args(["viewer", name]);
                command
            }
            None => {
                let mut command = Command::new(&self.shell);
                // A command line's tail, quoted by who wrote it.
                command.raw_arg(&program.arguments);
                command
            }
        };
        if let Some(folder) = own.parent() {
            command.current_dir(folder);
        }
        command.stdin(Stdio::piped()).stdout(outputs()).stderr(outputs()).creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn()?;
        if let Some(job) = &self.job {
            // SAFETY: both handles are open. One that doesn't get into the job runs all the same.
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
        }
        give(child.stdin.take(), &program.input);
        Ok(child)
    }
}

/// A job that ends what is in it when it is closed.
fn new_job() -> Option<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the struct is of the kind and length said, and a handle that isn't null is this one's to
    // close. It isn't one that programs started here inherit, or the job would outlive this process.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return None;
        }
        let job = OwnedHandle::from_raw_handle(job);
        let set = SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        );
        (set != 0).then_some(job)
    }
}

/// The folder of Windows' own programs, by Windows' word and not wherever PATH leads.
fn system_folder() -> PathBuf {
    let mut folder = [0u16; 512];
    // SAFETY: the buffer holds as many units as said.
    let length = unsafe { GetSystemDirectoryW(folder.as_mut_ptr(), folder.len() as u32) } as usize;
    match folder.get(..length) {
        Some(folder) if !folder.is_empty() => String::from_utf16_lossy(folder).into(),
        _ => r"C:\Windows\System32".into(),
    }
}

/// Whether it has ended, after waiting up to `wait` for that.
fn has_ended(child: &Child, wait: Duration) -> bool {
    // INFINITE is the number above the most here.
    let wait = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX).min(u32::MAX - 1);
    // SAFETY: the child holds the handle open.
    unsafe { WaitForSingleObject(child.as_raw_handle(), wait) == WAIT_OBJECT_0 }
}

/// Ends it and waits a moment until it is gone.
fn end(mut child: Child) {
    let _ = child.kill();
    has_ended(&child, GOING);
}

/// Gives a program its input with a line end after it, and then the input's end. On a thread, as a pipe
/// holds only so much of it, and the program may not read. With nothing to give the input ends at once.
fn give(pipe: Option<ChildStdin>, input: &str) {
    let Some(mut pipe) = pipe.filter(|_| !input.is_empty()) else { return };
    let mut bytes = to_ansi(input);
    bytes.extend_from_slice(b"\r\n");
    aside(move || {
        let _ = pipe.write_all(&bytes);
    });
}

/// One of a program's outputs, read by a thread as the program writes it.
struct Written {
    /// What came so far, up to a most. None once it was taken: what comes then is read and dropped.
    kept: Arc<Mutex<Option<Vec<u8>>>>,
    /// Closed when the output ended.
    end: Receiver<()>,
}

impl Written {
    fn of(pipe: Option<impl Read + Send + 'static>) -> Self {
        let kept = Arc::new(Mutex::new(Some(Vec::new())));
        let (reading, end) = mpsc::channel();
        if let Some(mut pipe) = pipe {
            let kept = kept.clone();
            aside(move || {
                let _reading = reading;
                let mut buffer = vec![0; 32 * 1024];
                loop {
                    let count = match pipe.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => count,
                        Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    if let Some(kept) = kept.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                        let room = MOST_KEPT - kept.len();
                        kept.extend_from_slice(&buffer[..count.min(room)]);
                    }
                }
            });
        }
        Written { kept, end }
    }

    /// All of it, or what there is of it by then.
    fn kept(self, until: Instant) -> Vec<u8> {
        let _ = self.end.recv_timeout(until.saturating_duration_since(Instant::now()));
        self.kept.lock().unwrap_or_else(PoisonError::into_inner).take().unwrap_or_default()
    }
}

/// Text from the console's code page, in which programs write to a pipe.
fn from_console(bytes: &[u8]) -> String {
    // No output is longer than MOST_KEPT, which fits.
    let length = bytes.len() as i32;
    if length == 0 {
        return String::new();
    }
    // SAFETY: the first call only counts, and the second writes as much as the first said there is.
    unsafe {
        let count = MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), length, null_mut(), 0);
        let mut units = vec![0u16; count.max(0) as usize];
        let count = MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), length, units.as_mut_ptr(), count);
        String::from_utf16_lossy(&units[..count.max(0) as usize])
    }
}

/// Text in Windows' ANSI code page, in which a program's input is written.
fn to_ansi(text: &str) -> Vec<u8> {
    let units: Vec<u16> = text.encode_utf16().collect();
    // An input comes in a line of at most 8 MiB, which fits.
    let length = units.len() as i32;
    if length == 0 {
        return Vec::new();
    }
    let page = |bytes: *mut u8, room: i32| {
        // SAFETY: the units are as many as said, and the bytes have the room said, or are only counted.
        unsafe {
            WideCharToMultiByte(CP_ACP, 0, units.as_ptr(), length, bytes, room, null(), null_mut()).max(0)
        }
    };
    let count = page(null_mut(), 0);
    let mut bytes = vec![0; count as usize];
    let count = page(bytes.as_mut_ptr(), count);
    bytes.truncate(count as usize);
    bytes
}

#[cfg(test)]
mod tests;
