// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Confine the decoder before it connects to QEMU or sees a byte from the guest.

#[cfg(target_os = "macos")]
use std::ffi::{CString, OsStr, c_char, c_int};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn CFBundleGetMainBundle() -> *const std::ffi::c_void;
    fn guesthouse_vdec_main(argc: c_int, argv: *const *const c_char) -> c_int;
}

/// As in guesthouse_vdec.m, the last path wins and --socket takes even a name starting with '-'.
/// Optional --vdec-service names the VM-scoped pvg-host Mach port for zero-copy IOSurface handoff.
#[cfg(target_os = "macos")]
fn parse_args(args: &[CString]) -> (Option<&OsStr>, Option<&str>) {
    let mut path = None;
    let mut service: Option<&str> = None;
    let mut remaining = args.iter().skip(1);
    while let Some(arg) = remaining.next() {
        if arg.as_c_str() == c"--socket" {
            if let Some(value) = remaining.next() {
                path = Some(value);
            }
        } else if arg.as_c_str() == c"--vdec-service" {
            if let Some(value) = remaining.next()
                && let Ok(text) = value.to_str()
                && !text.is_empty()
                && text.len() < 128
                && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                service = Some(text);
            }
        } else if !arg.as_bytes().starts_with(b"-") {
            path = Some(arg);
        }
    }
    let Some(path) = path else {
        return (None, service);
    };
    let bytes = path.as_bytes();
    const CAPACITY: usize =
        size_of::<libc::sockaddr_un>() - std::mem::offset_of!(libc::sockaddr_un, sun_path);
    ((bytes.len() < CAPACITY).then(|| OsStr::from_bytes(bytes)), service)
}

#[cfg(all(test, target_os = "macos"))]
fn socket(args: &[CString]) -> Option<&OsStr> {
    parse_args(args).0
}

/// One word, so that the entry in guesthouse_vdec.m passes over it as over any other option.
#[cfg(target_os = "macos")]
fn vmm_pid(args: &[CString]) -> Option<libc::pid_t> {
    let value =
        args.iter().skip(1).filter_map(|arg| arg.to_str().ok()?.strip_prefix("--vmm-pid=")).next_back()?;
    value.parse().ok().filter(|pid| *pid > 1)
}

/// Ends this process when `pid`, the machine's `guesthouse-vmm`, does. The decoder connects again
/// whenever it is dropped, so without this it would go on for ever where no agent is left to stop it.
#[cfg(target_os = "macos")]
fn end_with(pid: libc::pid_t) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    // SAFETY: kqueue takes no arguments. The descriptor stays open for the life of the process.
    let queue = unsafe { libc::kqueue() };
    if queue < 0 {
        return Err(Error::last_os_error());
    }
    let exit = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: a change list of one, and no room for events asked for.
    if unsafe { libc::kevent(queue, &exit, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        let error = Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            std::process::exit(0);
        }
        return Err(error);
    }
    std::thread::Builder::new().name("vmm-exit".into()).spawn(move || {
        // SAFETY: a plain C struct, written by the call below.
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: room for the one event asked for.
            let got = unsafe { libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) };
            if got < 0 && Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            // SAFETY: ends the process without running anything another thread may be in.
            unsafe { libc::_exit(0) };
        }
    })?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    let args: Vec<_> =
        std::env::args_os().map(|arg| CString::new(arg.as_bytes()).expect("no zero byte in argv")).collect();
    let (sock, service) = parse_args(&args);
    if let Some(path) = sock {
        if let Some(pid) = vmm_pid(&args)
            && let Err(why) = end_with(pid)
        {
            eprintln!("guesthouse-vdec: cannot watch guesthouse-vmm: {why}");
        }
        // IOSurface assumes the main bundle exists. Let CoreFoundation find it while it can
        // still read the executable's folder, even when running a build under the home folder.
        // SAFETY: the bundle belongs to CoreFoundation and we keep no reference to it.
        unsafe { CFBundleGetMainBundle() };
        guesthouse_helper_mac::jail::decode_with_service(std::path::Path::new(path), service);
    }
    // Leave the usage line and its exit code to the same entry as the standalone decoder.
    let mut argv: Vec<_> = args.iter().map(|arg| arg.as_ptr()).collect();
    argv.push(std::ptr::null());
    // SAFETY: the decoder only reads argv. The strings and the null-terminated array live until it returns.
    let code = unsafe { guesthouse_vdec_main(args.len() as c_int, argv.as_ptr()) };
    std::process::ExitCode::from(code as u8)
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("guesthouse-vdec: video decode runs on a Mac only");
    std::process::ExitCode::FAILURE
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    fn selected(arguments: &[&[u8]]) -> Option<Vec<u8>> {
        let mut args = vec![CString::new("vdec").unwrap()];
        args.extend(arguments.iter().map(|arg| CString::new(*arg).unwrap()));
        socket(&args).map(|name| name.as_bytes().to_vec())
    }

    #[test]
    fn the_socket_is_the_one_the_decoder_will_connect_to() {
        assert_eq!(selected(&[b"--ignored", b"first", b"--socket", b"-last"]), Some(b"-last".to_vec()));
        assert_eq!(selected(&[b"--socket", b"first", b"second", b"--socket"]), Some(b"second".to_vec()));
        assert_eq!(selected(&[b"--socket", b"\xff"]), Some(vec![255]));
        assert_eq!(selected(&[b""]), Some(vec![]));
        assert_eq!(selected(&[&[b'x'; 103]]), Some(vec![b'x'; 103]));
        assert_eq!(selected(&[&[b'x'; 104]]), None);
        assert_eq!(selected(&[b"--socket"]), None);
        assert_eq!(selected(&[b"--socket", b"last", b"--vmm-pid=12"]), Some(b"last".to_vec()));
    }

    #[test]
    fn the_vmm_is_a_whole_pid_of_another_program() {
        let pid = |arg: &str| vmm_pid(&[CString::new("vdec").unwrap(), CString::new(arg).unwrap()]);
        assert_eq!(pid("--vmm-pid=4711"), Some(4711));
        for bad in ["--vmm-pid", "--vmm-pid=", "--vmm-pid=0", "--vmm-pid=1", "--vmm-pid=-5", "--vmm-pid=12x"]
        {
            assert_eq!(pid(bad), None, "{bad}");
        }
    }
}
