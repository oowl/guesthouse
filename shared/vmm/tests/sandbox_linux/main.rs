// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Single-threaded Linux Landlock + strict seccomp-BPF + namespace confinement integration tests
//! (`harness = false`).
//!
//! Each test case runs in its own fresh single-threaded child process (`only_thread() == Ok(true)`)
//! so `sandbox::enter_strict` and `sandbox::try_unshare_vmm_namespaces` are proven against the real
//! running Linux kernel in both debug and `--release` builds.

#[cfg(target_os = "linux")]
mod linux;

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
}
