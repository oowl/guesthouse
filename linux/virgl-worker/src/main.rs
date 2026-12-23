// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The worker serves one VMM connection and exits when it closes.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(error) = guesthouse_virgl_worker::run() {
        eprintln!("{}: {error}", guesthouse_virgl_worker::WORKER_NAME);
        std::process::exit(2);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("guesthouse-virgl-worker is only supported on Linux");
    std::process::exit(2);
}
