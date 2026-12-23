// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! One WebDAV server in a machine's private run folder. With no arguments this
//! still serves one connection on stdin/stdout for older QEMU builds.

#[cfg(target_os = "macos")]
fn listen(socket: &std::ffi::OsStr) -> std::io::Result<()> {
    use guesthouse_share_core::{Access, Share, serve_listener};
    use std::env;
    use std::io::Error;
    use std::os::unix::net::UnixListener;

    let key = env::var("SHARE_KEY").unwrap_or_default();
    let (access, quarantine) = env::var("SHARE_ACCESS")
        .ok()
        .as_deref()
        .and_then(Access::policy)
        .ok_or_else(|| Error::other("invalid SHARE_ACCESS"))?;
    // Open the folder once, before publishing the socket.
    let share = if let Ok(encoded) = env::var("SHARE_MAC_FOLDERS") {
        let grants: Vec<guesthouse_core::share::folders::Grant> = serde_json::from_str(&encoded)?;
        guesthouse_core::share::folders::open(&key, &grants)?
    } else {
        let root = env::var_os("SHARE").ok_or_else(|| Error::other("missing SHARE"))?;
        Share::new(root.as_ref(), &key, access)?
    }
    .with_quarantine(quarantine)
    .with_drive_status(env::var_os("SHARE_DRIVE_STATUS").map(Into::into));
    serve_listener(share, &UnixListener::bind(socket)?)
}

/// Ends this process with the machine where no agent is left to do it: once the program that started
/// it has gone, it lives as long as the VMM whose pid and start time are in `vmm_pid_file`.
#[cfg(target_os = "macos")]
fn end_with_vmm(vmm_pid_file: std::path::PathBuf) -> std::io::Result<()> {
    use guesthouse_core::process;
    let starter = process::identify(std::os::unix::process::parent_id() as i32);
    std::thread::Builder::new().name("vmm-exit".into()).spawn(move || {
        if let Some(starter) = starter {
            process::wait_for_exit(&starter);
        }
        // Read only now: there is no VMM yet when this program starts.
        if let Some(vmm) = process::read_file(&vmm_pid_file) {
            process::wait_for_exit(&vmm);
        }
        std::process::exit(0);
    })?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn serve(socket: &std::ffi::OsStr, vmm_pid_file: Option<&std::ffi::OsStr>) -> std::process::ExitCode {
    let watched = vmm_pid_file.map_or(Ok(()), |file| end_with_vmm(file.into()));
    match watched.and_then(|()| listen(socket)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("guesthouse-share: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => guesthouse_share_core::run_stdio(),
        [arg] if arg == "--help" => {
            println!("guesthouse-share --socket PATH [--vmm-pid-file PATH]");
            ExitCode::SUCCESS
        }
        [arg, socket] if arg == "--socket" => serve(socket, None),
        [arg, socket, flag, file] if arg == "--socket" && flag == "--vmm-pid-file" => {
            serve(socket, Some(file))
        }
        _ => ExitCode::from(2),
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("guesthouse-share runs on macOS only.");
    std::process::ExitCode::FAILURE
}
