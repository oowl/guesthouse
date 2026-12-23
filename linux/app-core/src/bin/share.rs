//! `guesthouse-share`: QEMU starts this for each connection a guest makes to its shared folder, with
//! the connection on stdin and stdout, the folder in `SHARE`, its key in `SHARE_KEY` and whether the
//! guest may change it in `SHARE_ACCESS`.
//!
//! For `guesthouse-vmm` it serves every connection on a socket instead, for as long as the net helper runs
//! that brings them there: `guesthouse-share --socket PATH -- PROGRAM [ARG]...` starts the server, waits
//! until it says that it is set up, jail and all, and becomes PROGRAM. So the server needs nobody to end
//! it, and is there before the helper looks for it.

#[cfg(target_os = "linux")]
#[path = "share/linux.rs"]
mod linux;

#[cfg(target_os = "linux")]
use linux::main;

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("guesthouse-share runs on Linux only.");
    std::process::ExitCode::FAILURE
}
