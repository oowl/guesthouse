//! What the service needs of Windows, on a Windows with no service of ours.

use super::process::{Job, Process};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

/// How long a busy PC may take for what is a moment's work.
const PATIENCE: Duration = Duration::from_secs(20);

fn system() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32")
}

fn cmd(words: &str) -> Process {
    Process::start(&system().join("cmd.exe"), words, &system()).unwrap()
}

/// The ping this process started, once there is one. Windows gives it a console host as a child too.
fn ping_of(parent: u32) -> u32 {
    let until = Instant::now() + PATIENCE;
    while Instant::now() < until {
        // SAFETY: the snapshot is closed by its owner, and the entry has the size it says.
        unsafe {
            let list = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            assert_ne!(list, INVALID_HANDLE_VALUE);
            let list = super::owned(list).unwrap();
            let list = std::os::windows::io::AsRawHandle::as_raw_handle(&list);
            let mut entry =
                PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(list, &mut entry);
            while more != 0 {
                let end = entry.szExeFile.iter().position(|&unit| unit == 0).unwrap_or(0);
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if entry.th32ParentProcessID == parent && name.eq_ignore_ascii_case("ping.exe") {
                    return entry.th32ProcessID;
                }
                more = Process32NextW(list, &mut entry);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("process {parent} started no ping");
}

#[test]
fn a_process_says_how_it_ended() {
    let process = cmd("/c exit 3");
    let until = Instant::now() + PATIENCE;
    while process.ended().is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(process.ended(), Some(3));
    let process = cmd("/c exit -5");
    // SAFETY: the handle is open for as long as the process's owner.
    unsafe { WaitForSingleObject(process.handle(), PATIENCE.as_millis() as u32) };
    assert_eq!(process.ended(), Some(-5));
    assert!(process.end(Duration::ZERO).is_ok(), "it is gone already");
}

#[test]
fn a_process_that_goes_on_is_ended() {
    let process = cmd("/c ping -n 60 127.0.0.1");
    assert_eq!(process.ended(), None);
    process.end(PATIENCE).unwrap();
    assert_eq!(process.ended(), Some(1));
}

#[test]
fn a_file_that_is_no_program_is_not_started() {
    let folder = std::env::temp_dir();
    let file = folder.join(format!("guesthouse-service-test-{}.exe", std::process::id()));
    assert!(Process::start(&file, "agent", &folder).is_err(), "it is not there");
    std::fs::write(&file, "not a program").unwrap();
    let started = Process::start(&file, "agent", &folder);
    let _ = std::fs::remove_file(&file);
    assert!(started.is_err());
}

#[test]
fn a_job_ends_its_process_and_not_what_that_started() {
    let job = Job::new().unwrap();
    let process = cmd("/c ping -n 60 127.0.0.1");
    job.hold(&process).unwrap();
    let child = ping_of(process.id);
    // SAFETY: the process runs for a minute, so the number is still its own.
    let child =
        super::owned(unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, child) }).unwrap();
    let child = std::os::windows::io::AsRawHandle::as_raw_handle(&child);
    drop(job);
    // SAFETY: both handles are open; the child is ended here, as nothing else does.
    unsafe {
        let ended = WaitForSingleObject(process.handle(), PATIENCE.as_millis() as u32);
        let child_ended = WaitForSingleObject(child, 1000);
        TerminateProcess(child, 0);
        assert_eq!(ended, WAIT_OBJECT_0, "the job's process goes on");
        assert_ne!(child_ended, WAIT_OBJECT_0, "what it started ended with it");
    }
}

#[test]
fn run_by_hand_it_is_no_service() {
    assert_eq!(super::run(&[]), 1);
    assert_eq!(super::run(&[r"C:\ProgramData\Guesthouse".into()]), 1);
}
