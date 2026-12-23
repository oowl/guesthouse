//! The Windows service `GuesthouseAgent`, which keeps the agent running for as long as this Windows is
//! a VM of Guesthouse's, and has the broker for requests to the users' sessions. On a PC that starts
//! the same Windows it runs neither.
//!
//! guest-tools.ps1 makes the service, with a copy of this program named for its bytes and the folder of
//! the log as its command line. handover.ps1 first tries a new copy as a second service with a name of
//! its own, which works as Windows ignores the name in the code for a service that has its process to
//! itself.
//!
//! The host mends a guest through its agent, so nothing here may leave a guest without one: a fault in
//! the broker doesn't stop the agent, an agent that ends is started again, and when the program itself
//! doesn't run the service's own copy does its work ([`turns`]).

use crate::broker::append_log;
use crate::broker::windows::{Broker, Log};
use crate::stamp::now;
use process::{Job, Process, owned, wide};
use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use turns::{LOOK, Runs, Stamp, Turns};
use windows_sys::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, NO_ERROR, WAIT_FAILED};
use windows_sys::Win32::System::RemoteDesktop::WTSSESSION_NOTIFICATION;
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};
use windows_sys::Win32::UI::WindowsAndMessaging::{WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT};
use windows_sys::core::PWSTR;

mod process;
#[cfg(test)]
mod tests;
mod turns;

const NAME: &str = "GuesthouseAgent";
const LOG_NAME: &str = "agent-service.log";
const AGENT_WORDS: &str = "agent --restart-on-change";
/// How long an agent that was ended has to be gone.
const AGENT_GONE: Duration = Duration::from_secs(5);
/// How long Windows is told a start or a stop may take.
const PATIENCE_MS: u32 = 15_000;

/// Where the service finds its programs and writes its log. The programs come from its own folder
/// alone, where only administrators write.
struct Places {
    /// The file this process runs from.
    own: PathBuf,
    folder: PathBuf,
    data: PathBuf,
}

/// Set before Windows calls [`service_main`], which is given nothing else of ours.
static PLACES: OnceLock<Places> = OnceLock::new();
/// Set before Windows is given [`on_control`].
static SERVICE: OnceLock<Service> = OnceLock::new();

/// Runs as the service until Windows stops it. The first word is the folder of the log.
pub fn run(args: &[String]) -> i32 {
    let Some(places) = places(args.first()) else {
        eprintln!("the folder of this program was not found");
        return 1;
    };
    let _ = PLACES.set(places);
    let mut name = wide(OsStr::new(NAME));
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends in an empty entry, and it and the name outlive the call, which returns
    // once the service has stopped.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        let why = io::Error::last_os_error();
        eprintln!("this is the service {NAME}, which only Windows' service manager can start: {why}");
        return 1;
    }
    0
}

fn places(data: Option<&String>) -> Option<Places> {
    let own = std::env::current_exe().ok()?;
    let folder = own.parent()?.to_path_buf();
    let data = data.filter(|data| !data.is_empty()).map_or_else(|| folder.clone(), PathBuf::from);
    Some(Places { own, folder, data })
}

/// How far the service has come. It only goes forward, so that a report from the control handler and
/// one from the loop can't cross and have Windows take a stopping service for a running one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    New,
    Starting,
    Running,
    Stopping,
    Stopped,
}

struct Status {
    stage: Stage,
    /// Windows' handle for the reports, as a number; 0 until there is one.
    handle: usize,
}

/// What the loop and the control handler share.
struct Service {
    status: Mutex<Status>,
    /// Signalled once the service is to stop.
    stop: OwnedHandle,
    broker: Broker,
    broker_failed: AtomicBool,
    log: Log,
}

impl Service {
    fn new(places: &Places) -> io::Result<Self> {
        // SAFETY: an event with no name, not signalled, that stays signalled once it is.
        let stop = owned(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        let file = places.data.join(LOG_NAME);
        // A line that can't be written must not end the service either.
        let log: Log = Arc::new(move |line: &str| {
            let _ = catch_unwind(|| append_log(&file, &format!("{} {line}", now())));
        });
        Ok(Self {
            status: Mutex::new(Status { stage: Stage::New, handle: 0 }),
            stop,
            broker: Broker::new(places.folder.clone(), places.data.clone(), Arc::clone(&log)),
            broker_failed: AtomicBool::new(false),
            log,
        })
    }

    fn log(&self, line: &str) {
        (self.log)(line);
    }

    fn report(&self, stage: Stage) {
        let mut status = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        if stage <= status.stage {
            return;
        }
        status.stage = stage;
        let (state, accepted, patience) = match stage {
            Stage::New => return,
            Stage::Starting => (SERVICE_START_PENDING, 0, PATIENCE_MS),
            Stage::Running => (
                SERVICE_RUNNING,
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
                0,
            ),
            Stage::Stopping => (SERVICE_STOP_PENDING, 0, PATIENCE_MS),
            Stage::Stopped => (SERVICE_STOPPED, 0, 0),
        };
        let report = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: NO_ERROR,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: patience,
        };
        if status.handle != 0 {
            // SAFETY: the handle is the one Windows gave for this service, and is never closed.
            unsafe { SetServiceStatus(status.handle as SERVICE_STATUS_HANDLE, &report) };
        }
    }

    fn is_stopping(&self) -> bool {
        self.status.lock().unwrap_or_else(PoisonError::into_inner).stage >= Stage::Stopping
    }

    fn ask_to_stop(&self) {
        self.report(Stage::Stopping);
        // SAFETY: the event is open for as long as the process.
        unsafe { SetEvent(self.stop.as_raw_handle()) };
    }

    /// Has the broker do something. A fault of its would otherwise end the service, and the agent with
    /// it, at every start anew.
    fn with_broker(&self, work: impl FnOnce(&Broker)) {
        let failed = catch_unwind(AssertUnwindSafe(|| work(&self.broker))).is_err();
        if failed && !self.broker_failed.swap(true, Ordering::Relaxed) {
            self.log("a fault in the broker: requests to the sessions may not work");
        }
    }
}

/// The service itself, on a thread Windows made. Ending the process without a report of a stop has
/// Windows start the service again.
unsafe extern "system" fn service_main(_count: u32, _words: *mut PWSTR) {
    let Some(places) = PLACES.get() else { std::process::exit(1) };
    let Ok(new) = Service::new(places) else { std::process::exit(1) };
    let service = SERVICE.get_or_init(|| new);
    let name = wide(OsStr::new(NAME));
    // SAFETY: the name ends in a NUL, and what the handler uses is there from here on.
    let handle = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(on_control), null()) };
    if handle.is_null() {
        service.log(&format!("Windows took no control handler: {}", io::Error::last_os_error()));
        std::process::exit(1);
    }
    service.status.lock().unwrap_or_else(PoisonError::into_inner).handle = handle as usize;
    service.report(Stage::Starting);
    service.log(&format!("the service started, process {}", std::process::id()));
    let mut keeper = Keeper::new(places, service);
    service.report(Stage::Running);
    keeper.run();
    service.with_broker(Broker::stop);
    service.log("the service stopped");
    service.report(Stage::Stopped);
}

/// Windows waits for this, so it only passes on what it is told.
unsafe extern "system" fn on_control(
    control: u32,
    event: u32,
    data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(service) = SERVICE.get() {
                service.ask_to_stop();
            }
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            if let Some(service) = SERVICE.get()
                && !data.is_null()
            {
                // SAFETY: with this control Windows gives this structure, for as long as the call.
                let session = unsafe { (*data.cast::<WTSSESSION_NOTIFICATION>()).dwSessionId };
                match event {
                    WTS_CONSOLE_CONNECT => service.with_broker(|broker| broker.console_connected(session)),
                    WTS_CONSOLE_DISCONNECT => {
                        service.with_broker(|broker| broker.console_disconnected(session));
                    }
                    _ => {}
                }
            }
        }
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    }
    NO_ERROR
}

struct Agent {
    process: Process,
    runs: Runs,
    since: Instant,
}

/// The service's loop, and what it keeps going.
struct Keeper<'a> {
    places: &'a Places,
    service: &'a Service,
    /// Guesthouse's program, which the agent is unless it doesn't work.
    program: PathBuf,
    job: Option<Job>,
    agent: Option<Agent>,
    turns: Turns,
    /// No agent is started before this.
    due: Instant,
    /// Whether this is the VM, as far as Windows has said.
    in_vm: Option<bool>,
    asked: bool,
}

impl<'a> Keeper<'a> {
    fn new(places: &'a Places, service: &'a Service) -> Self {
        let job = Job::new();
        if let Err(why) = &job {
            service.log(&format!("no job for the agent: {why}"));
        }
        Self {
            places,
            service,
            program: places.folder.join(crate::PROGRAM),
            job: job.ok(),
            agent: None,
            turns: Turns::default(),
            due: Instant::now(),
            in_vm: None,
            asked: false,
        }
    }

    /// Until the service is to stop. The agent is ended then, by the job at the latest, which goes with
    /// this process.
    fn run(&mut self) {
        while !self.service.is_stopping() {
            self.see_agent();
            self.see_controller();
            // The agent comes before the broker, as it matters more.
            match self.in_vm {
                Some(true) => {
                    self.start_agent();
                    self.service.with_broker(Broker::start);
                }
                Some(false) => {
                    self.end_agent();
                    self.service.with_broker(Broker::stop);
                }
                None => {}
            }
            self.wait();
        }
        self.end_agent();
    }

    /// Whether the agent has ended by itself, and when the next one starts.
    fn see_agent(&mut self) {
        let Some(agent) = &self.agent else { return };
        let Some(code) = agent.process.ended() else { return };
        let ran = agent.since.elapsed();
        let wait = self.turns.ended(agent.runs, code, ran, stamp(&self.program));
        self.service.log(&format!(
            "the agent ended with {code} after {} s; the next start is in {} s",
            ran.as_secs(),
            wait.as_secs()
        ));
        self.agent = None;
        self.due = Instant::now() + wait;
    }

    /// When Windows doesn't say, what it said before still holds.
    fn see_controller(&mut self) {
        let here = crate::controller::here();
        let first = !std::mem::replace(&mut self.asked, true);
        if here.is_some() && here != self.in_vm {
            self.in_vm = here;
            self.service.log(if here == Some(true) {
                "the VM's serial controller is there"
            } else {
                "the VM's serial controller is not there: no agent runs"
            });
        } else if here.is_none() && first {
            self.service.log("Windows did not say yet whether the VM's serial controller is there");
        }
    }

    fn start_agent(&mut self) {
        if self.agent.is_some() || Instant::now() < self.due {
            return;
        }
        let runs = self.turns.pick(stamp(&self.program));
        let (file, why) = match runs {
            Runs::Program => (&self.program, ""),
            Runs::OwnCopy => (&self.places.own, ", as guesthouse-guest.exe is not there or does not work"),
        };
        let name = file.file_name().unwrap_or_default().display();
        match Process::start(file, AGENT_WORDS, &self.places.folder) {
            Ok(process) => {
                self.service.log(&format!("the agent started: {name}, process {}{why}", process.id));
                if let Some(job) = &self.job
                    && let Err(why) = job.hold(&process)
                {
                    self.service.log(&format!("the job did not take the agent: {why}"));
                }
                self.agent = Some(Agent { process, runs, since: Instant::now() });
            }
            Err(error) => {
                let wait = self.turns.refused(runs);
                self.due = Instant::now() + wait;
                self.service.log(&format!(
                    "the agent could not start: {name}: {error}; the next try is in {} s",
                    wait.as_secs()
                ));
            }
        }
    }

    /// Ends the agent there is. One that isn't gone in time is kept, for the next look to try again.
    fn end_agent(&mut self) {
        let Some(agent) = &self.agent else { return };
        match agent.process.end(AGENT_GONE) {
            Ok(()) => {
                self.service.log("the agent was stopped");
                self.agent = None;
                self.due = Instant::now();
            }
            Err(why) => self.service.log(&format!("the agent could not be stopped: {why}")),
        }
    }

    /// Until the next look: a while, or as soon as the agent ends, a start is due or the service is to
    /// stop.
    fn wait(&self) {
        let mut handles = [self.service.stop.as_raw_handle(), null_mut()];
        let mut count = 1;
        let mut within = LOOK;
        if let Some(agent) = &self.agent {
            handles[1] = agent.process.handle();
            count = 2;
        } else if self.in_vm == Some(true) {
            within = within.min(self.due.saturating_duration_since(Instant::now()));
        }
        // Rounded up, so it doesn't wake just before a start is due.
        let milliseconds = within.as_millis() as u32 + 1;
        // SAFETY: as many handles as said, all open during the call.
        let woken = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, milliseconds) };
        if woken == WAIT_FAILED {
            std::thread::sleep(LOOK);
        }
    }
}

/// What the program's file is now, or `None` when there is none to be read.
fn stamp(file: &Path) -> Option<Stamp> {
    let about = std::fs::metadata(file).ok()?;
    Some((about.modified().ok()?, about.len()))
}
