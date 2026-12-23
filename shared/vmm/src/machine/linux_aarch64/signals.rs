// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! SIGTERM and SIGINT of an ARM64 machine.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use super::ArmPlatformWorker;
use crate::hypervisor::kvm::aarch64::Arm64KvmCoordinator;
use crate::psci::ExitReason;

/// Block termination signals while still single threaded. Every later thread
/// inherits the mask, so signalfd can service SIGINT/SIGTERM without installing
/// a process-global signal handler or racing the closure of a self-pipe.
pub struct Arm64TerminationSignals {
    previous: libc::sigset_t,
    fd: Arc<OwnedFd>,
    // Restore the mask on the very thread that changed it.
    _local: std::marker::PhantomData<*mut ()>,
}

impl Arm64TerminationSignals {
    pub fn block() -> io::Result<Self> {
        // SAFETY: sigemptyset initializes the signal set, the two signal numbers
        // are valid and pthread_sigmask writes the complete previous mask.
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            let mut previous: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            let err = libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut previous);
            if err != 0 {
                return Err(io::Error::from_raw_os_error(err));
            }
            let raw = libc::signalfd(-1, &mask, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
            if raw < 0 {
                let err = io::Error::last_os_error();
                libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
                return Err(err);
            }
            Ok(Self { previous, fd: Arc::new(OwnedFd::from_raw_fd(raw)), _local: std::marker::PhantomData })
        }
    }

    pub fn start(&self, coord: Arc<Arm64KvmCoordinator>) -> io::Result<ArmPlatformWorker> {
        let stop = Arc::new(crate::os::WakePipe::new()?);
        let poller = crate::os::EventPoller::new()?;
        let fd = self.fd.clone();
        poller.register(stop.read_raw(), 0, true, false)?;
        poller.register(fd.as_raw_fd(), 1, true, false)?;
        let worker = std::thread::Builder::new().name("arm-signal".into()).spawn(move || {
            let mut events = [crate::os::PollEvent::default(); 2];
            loop {
                let ready = match poller.wait(&mut events, None) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => other?,
                };
                for event in &events[..ready] {
                    if event.token == 0 {
                        return Ok(());
                    }
                    let mut buf = [0u8; size_of::<libc::signalfd_siginfo>()];
                    // SAFETY: the live signalfd returns one complete record into buf.
                    if unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {
                        coord.request_shutdown(ExitReason::Quit);
                    }
                }
            }
        })?;
        Ok(ArmPlatformWorker { stop, worker: Some(worker) })
    }
}

impl Drop for Arm64TerminationSignals {
    fn drop(&mut self) {
        // SAFETY: previous was initialized by pthread_sigmask on this same thread.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut());
        }
    }
}
