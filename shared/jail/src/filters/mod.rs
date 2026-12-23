//! The filters: allow-lists for the daemon, `guesthouse-vmm`, `guesthouse-kosm-helper` and
//! `guesthouse-share`, and a deny-list for QEMU. Why they differ is in each module.

mod daemon;
mod qemu;
mod share_server;
mod share_writes;
pub mod vmm;

pub use daemon::daemon;
pub use qemu::{qemu, tpm};
pub use share_server::share_server;
pub use vmm::{
    kosm_audio_helper, kosm_fs_supervisor, kosm_net_helper, kosm_net_helper_bridged,
    kosm_net_helper_only_through, kosm_net_helper_with_guestfwd, kosm_swtpm, kosm_usb_helper, nvfwd_sensord,
    nvfwd_worker, virgl_worker, virgl_worker_software, vmm_strict, vmm_strict_with_drives,
};

use crate::seccomp::{Action, Rule};

/// Unified Linux >= 6.6 `fchmodat2` syscall number (`452` on both `x86_64` and `aarch64`;
/// currently absent from `libc`'s `aarch64` bindings).
const SYS_FCHMODAT2: libc::c_long = 452;

/// `renameat` syscall number. Linux `arm64` enables `__ARCH_WANT_RENAMEAT` (`38`), though
/// `libc`'s `aarch64-unknown-linux-gnu` module omits `SYS_renameat`.
#[cfg(target_arch = "x86_64")]
const SYS_RENAMEAT: libc::c_long = libc::SYS_renameat;
#[cfg(target_arch = "aarch64")]
const SYS_RENAMEAT: libc::c_long = 38;

/// `getrlimit` / `setrlimit` syscall numbers. Linux `arm64` enables `__ARCH_WANT_SET_GET_RLIMIT`
/// (`163` / `164`), though `libc`'s `aarch64-unknown-linux-gnu` module omits them.
#[cfg(target_arch = "x86_64")]
const SYS_GETRLIMIT: libc::c_long = libc::SYS_getrlimit;
#[cfg(target_arch = "aarch64")]
const SYS_GETRLIMIT: libc::c_long = 163;

#[cfg(target_arch = "x86_64")]
const SYS_SETRLIMIT: libc::c_long = libc::SYS_setrlimit;
#[cfg(target_arch = "aarch64")]
const SYS_SETRLIMIT: libc::c_long = 164;

/// `kexec_file_load` syscall number (`294` on Linux `arm64`; present in `libc` gnu/aarch64 but
/// absent from musl/aarch64).
#[cfg(target_arch = "x86_64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = libc::SYS_kexec_file_load;
#[cfg(target_arch = "aarch64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;

#[cfg(target_arch = "x86_64")]
const _: () = assert!(SYS_FCHMODAT2 == libc::SYS_fchmodat2);

#[cfg(all(target_arch = "aarch64", target_env = "gnu"))]
const _: () = assert!(SYS_KEXEC_FILE_LOAD == libc::SYS_kexec_file_load);

#[cfg(all(target_arch = "aarch64", target_env = "musl"))]
const _: () = {
    assert!(SYS_RENAMEAT == libc::SYS_renameat);
    assert!(SYS_GETRLIMIT == libc::SYS_getrlimit);
    assert!(SYS_SETRLIMIT == libc::SYS_setrlimit);
};

fn all(calls: &[libc::c_long], action: Action) -> impl Iterator<Item = Rule> + '_ {
    calls.iter().map(move |call| Rule::always(*call, action))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seccomp::{self, Filter};

    /// Syscall names present on `x86_64-unknown-linux-gnu` that do NOT exist in `libc` on
    /// `aarch64-unknown-linux-gnu` (either omitted from Linux `asm-generic/unistd.h` or missing
    /// from `libc`'s `gnu/b64/aarch64` table). Any code reference to these inside filter modules
    /// MUST be explicitly gated behind `#[cfg(target_arch = "x86_64")]`.
    const X86_ONLY_LIBC_SYSCALLS: &[&str] = &[
        // Legacy file/path syscalls omitted from asm-generic/unistd.h
        "SYS_open",
        "SYS_creat",
        "SYS_access",
        "SYS_stat",
        "SYS_lstat",
        "SYS_chmod",
        "SYS_chown",
        "SYS_lchown",
        "SYS_mkdir",
        "SYS_rmdir",
        "SYS_unlink",
        "SYS_rename",
        "SYS_link",
        "SYS_symlink",
        "SYS_readlink",
        "SYS_mknod",
        "SYS_utime",
        "SYS_utimes",
        "SYS_futimesat",
        // Legacy fd/poll/process syscalls omitted from asm-generic/unistd.h
        "SYS_poll",
        "SYS_select",
        "SYS_epoll_wait",
        "SYS_epoll_create",
        "SYS_dup2",
        "SYS_pipe",
        "SYS_fork",
        "SYS_vfork",
        "SYS_inotify_init",
        "SYS_eventfd",
        "SYS_signalfd",
        "SYS_timerfd",
        "SYS_alarm",
        "SYS_pause",
        "SYS_time",
        "SYS_uselib",
        "SYS_ustat",
        "SYS_sysfs",
        // x86-specific syscalls
        "SYS_arch_prctl",
        "SYS_ioperm",
        "SYS_iopl",
        "SYS_modify_ldt",
        "SYS_get_thread_area",
        "SYS_set_thread_area",
        "SYS_tuxcall",
        "SYS_security",
        "SYS_vserver",
        "SYS_epoll_ctl_old",
        "SYS_epoll_wait_old",
        // Absent from libc's gnu/b64/aarch64 (must use the portable `filters::SYS_*` constants)
        "SYS_fchmodat2",
        "SYS_renameat",
        "SYS_getrlimit",
        "SYS_setrlimit",
    ];

    fn strip_comments_and_strings(line: &str) -> String {
        let code = line.split("//").next().unwrap_or("");
        let mut out = String::with_capacity(code.len());
        let mut in_string = false;
        let mut escaped = false;
        for ch in code.chars() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            if ch == '"' {
                in_string = true;
                out.push(' ');
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn audit_source_for_ungated_x86_syscalls(file: &str, source: &str) {
        let mut pending_x86_cfg = false;
        let mut x86_block_depth: Option<i32> = None;
        let mut brace_depth: i32 = 0;

        for (idx, raw_line) in source.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }
            if raw_line.contains(r#"#[cfg(target_arch = "x86_64")]"#) {
                pending_x86_cfg = true;
            }
            // Keep `pending_x86_cfg` active across sibling attributes (e.g. `#[test]`).
            if trimmed.starts_with("#[") && trimmed.ends_with(']') {
                continue;
            }

            let code = strip_comments_and_strings(raw_line);
            let open_braces = code.chars().filter(|&c| c == '{').count() as i32;
            let close_braces = code.chars().filter(|&c| c == '}').count() as i32;

            if x86_block_depth.is_none() && pending_x86_cfg && open_braces > close_braces {
                x86_block_depth = Some(brace_depth);
                pending_x86_cfg = false;
            }

            let guarded = pending_x86_cfg || x86_block_depth.is_some();
            if !guarded {
                for token in code.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                    if X86_ONLY_LIBC_SYSCALLS.contains(&token) {
                        panic!(
                            "{file}:{line_no}: ungated x86-only syscall `{token}` (must be gated \
                             with `#[cfg(target_arch = \"x86_64\")]` or replaced with a portable constant)"
                        );
                    }
                }
            }

            if pending_x86_cfg && (code.contains(',') || code.contains(';')) {
                pending_x86_cfg = false;
            }
            brace_depth += open_braces - close_braces;
            if let Some(target_depth) = x86_block_depth
                && brace_depth <= target_depth
            {
                x86_block_depth = None;
            }
        }
    }

    fn has_allow(filter: &Filter, call: libc::c_long) -> bool {
        filter.rules.iter().any(|rule| rule.call == call && rule.action == Action::Allow)
    }

    fn denies_unconditionally(filter: &Filter, call: libc::c_long) -> bool {
        filter
            .rules
            .iter()
            .any(|rule| rule.call == call && rule.when.is_none() && rule.action != Action::Allow)
    }

    #[test]
    fn filter_sources_gate_every_x86_legacy_syscall() {
        for (name, source) in [
            ("shared/jail/src/filters/daemon.rs", include_str!("daemon.rs")),
            ("shared/jail/src/filters/qemu.rs", include_str!("qemu.rs")),
            ("shared/jail/src/filters/vmm.rs", include_str!("vmm.rs")),
            ("shared/jail/src/filters/vmm/fs_supervisor.rs", include_str!("vmm/fs_supervisor.rs")),
            ("shared/jail/src/filters/vmm/net_audio.rs", include_str!("vmm/net_audio.rs")),
            ("shared/jail/src/filters/vmm/nvfwd.rs", include_str!("vmm/nvfwd.rs")),
            ("shared/jail/src/filters/vmm/swtpm.rs", include_str!("vmm/swtpm.rs")),
            ("shared/jail/src/filters/vmm/usbfs.rs", include_str!("vmm/usbfs.rs")),
            ("shared/jail/src/filters/vmm/virgl.rs", include_str!("vmm/virgl.rs")),
            ("shared/jail/src/filters/share_server.rs", include_str!("share_server.rs")),
            ("shared/jail/src/filters/share_writes.rs", include_str!("share_writes.rs")),
        ] {
            audit_source_for_ungated_x86_syscalls(name, source);
        }
    }

    #[test]
    fn all_filters_compile_and_preserve_generic_syscalls() {
        let all_filters = [
            ("daemon", daemon(1)),
            ("qemu(false,false,false)", qemu(false, false, false)),
            ("qemu(true,true,true)", qemu(true, true, true)),
            ("tpm", tpm()),
            ("vmm_strict", vmm_strict()),
            ("vmm_strict_with_drives", vmm_strict_with_drives()),
            ("kosm_net_helper", kosm_net_helper()),
            ("kosm_net_helper_with_guestfwd", kosm_net_helper_with_guestfwd()),
            ("kosm_net_helper_only_through(false,true)", kosm_net_helper_only_through(false, true)),
            ("kosm_net_helper_bridged", kosm_net_helper_bridged()),
            ("kosm_audio_helper", kosm_audio_helper()),
            ("kosm_usb_helper", kosm_usb_helper()),
            ("kosm_fs_supervisor(false)", kosm_fs_supervisor(false)),
            ("kosm_fs_supervisor(true)", kosm_fs_supervisor(true)),
            ("kosm_swtpm", kosm_swtpm()),
            ("nvfwd_worker(false)", nvfwd_worker(false)),
            ("nvfwd_worker(true)", nvfwd_worker(true)),
            ("nvfwd_sensord", nvfwd_sensord()),
            ("virgl_worker(false)", virgl_worker(false)),
            ("virgl_worker(true)", virgl_worker(true)),
            ("virgl_worker_software", virgl_worker_software()),
            ("share_server(false)", share_server(false)),
            ("share_server(true)", share_server(true)),
        ];
        for (name, filter) in &all_filters {
            assert!(seccomp::ready(filter).is_ok(), "{name} failed BPF compilation");
        }

        // Verify modern asm-generic syscall equivalents are present on all architectures.
        let daemon_filter = daemon(1);
        for call in [
            libc::SYS_openat,
            libc::SYS_ppoll,
            libc::SYS_epoll_pwait,
            libc::SYS_epoll_pwait2,
            libc::SYS_pselect6,
            libc::SYS_dup3,
            libc::SYS_pipe2,
            libc::SYS_newfstatat,
            libc::SYS_faccessat,
            libc::SYS_mkdirat,
            libc::SYS_unlinkat,
            SYS_RENAMEAT,
            libc::SYS_renameat2,
            libc::SYS_symlinkat,
            libc::SYS_readlinkat,
            SYS_GETRLIMIT,
            libc::SYS_prlimit64,
        ] {
            assert!(has_allow(&daemon_filter, call), "daemon must allow generic syscall {call}");
        }

        let qemu_filter = qemu(false, false, false);
        for call in [
            libc::SYS_fchmodat,
            SYS_FCHMODAT2,
            libc::SYS_fchownat,
            libc::SYS_utimensat,
            libc::SYS_setxattr,
            libc::SYS_lsetxattr,
            libc::SYS_removexattr,
            libc::SYS_lremovexattr,
            libc::SYS_truncate,
            SYS_KEXEC_FILE_LOAD,
        ] {
            assert!(denies_unconditionally(&qemu_filter, call), "qemu must deny generic syscall {call}");
        }

        let tpm_filter = tpm();
        assert!(!denies_unconditionally(&tpm_filter, libc::SYS_fchmodat));
        assert!(!denies_unconditionally(&tpm_filter, SYS_FCHMODAT2));
        assert!(denies_unconditionally(&tpm_filter, libc::SYS_fchownat));
        assert!(denies_unconditionally(&tpm_filter, libc::SYS_utimensat));

        let vmm_filter = vmm_strict();
        for call in [
            libc::SYS_epoll_pwait,
            libc::SYS_epoll_pwait2,
            libc::SYS_ppoll,
            libc::SYS_dup3,
            libc::SYS_pipe2,
            libc::SYS_fstat,
            libc::SYS_fstatfs,
        ] {
            assert!(has_allow(&vmm_filter, call), "vmm_strict must allow generic syscall {call}");
        }

        let fs_filter = kosm_fs_supervisor(false);
        for call in [
            libc::SYS_inotify_init1,
            libc::SYS_openat,
            libc::SYS_openat2,
            libc::SYS_dup3,
            libc::SYS_pipe2,
            libc::SYS_newfstatat,
            libc::SYS_faccessat,
            libc::SYS_mkdirat,
            libc::SYS_unlinkat,
            SYS_RENAMEAT,
            libc::SYS_renameat2,
            SYS_GETRLIMIT,
            SYS_SETRLIMIT,
            libc::SYS_clone,
        ] {
            assert!(has_allow(&fs_filter, call), "kosm_fs_supervisor must allow generic syscall {call}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_64_filters_retain_legacy_rules_unchanged() {
        let daemon_filter = daemon(1);
        for call in [
            libc::SYS_open,
            libc::SYS_poll,
            libc::SYS_select,
            libc::SYS_epoll_wait,
            libc::SYS_dup2,
            libc::SYS_stat,
            libc::SYS_lstat,
            libc::SYS_access,
            libc::SYS_readlink,
            libc::SYS_unlink,
            libc::SYS_rename,
            libc::SYS_renameat,
            libc::SYS_mkdir,
            libc::SYS_symlink,
            libc::SYS_getrlimit,
        ] {
            assert!(has_allow(&daemon_filter, call), "daemon(x86_64) must retain {call}");
        }

        let qemu_filter = qemu(false, false, false);
        for call in [
            libc::SYS_iopl,
            libc::SYS_ioperm,
            libc::SYS_chmod,
            libc::SYS_fchmodat2,
            libc::SYS_chown,
            libc::SYS_lchown,
            libc::SYS_utime,
            libc::SYS_utimes,
            libc::SYS_futimesat,
        ] {
            assert!(denies_unconditionally(&qemu_filter, call), "qemu(x86_64) must still deny {call}");
        }

        let tpm_filter = tpm();
        for call in [libc::SYS_chmod, libc::SYS_fchmodat, libc::SYS_fchmodat2] {
            assert!(!denies_unconditionally(&tpm_filter, call), "tpm(x86_64) must allow {call}");
        }
        for call in
            [libc::SYS_chown, libc::SYS_lchown, libc::SYS_utime, libc::SYS_utimes, libc::SYS_futimesat]
        {
            assert!(denies_unconditionally(&tpm_filter, call), "tpm(x86_64) must still deny {call}");
        }

        let vmm_filter = vmm_strict();
        for allowed in [libc::SYS_dup2, libc::SYS_pipe, libc::SYS_epoll_wait, libc::SYS_poll] {
            assert!(has_allow(&vmm_filter, allowed), "vmm_strict(x86_64) must retain {allowed}");
        }
        for denied in [libc::SYS_open, libc::SYS_fork, libc::SYS_vfork, libc::SYS_arch_prctl] {
            assert!(!has_allow(&vmm_filter, denied), "vmm_strict(x86_64) must still deny {denied}");
        }

        let fs_filter = kosm_fs_supervisor(false);
        for allowed in [
            libc::SYS_inotify_init,
            libc::SYS_open,
            libc::SYS_fork,
            libc::SYS_vfork,
            libc::SYS_arch_prctl,
            libc::SYS_getrlimit,
            libc::SYS_setrlimit,
            libc::SYS_rmdir,
        ] {
            assert!(has_allow(&fs_filter, allowed), "kosm_fs_supervisor(x86_64) must retain {allowed}");
        }
        for denied in [libc::SYS_chmod, libc::SYS_fchmodat2, libc::SYS_chown] {
            assert!(!has_allow(&fs_filter, denied), "kosm_fs_supervisor(x86_64) must still deny {denied}");
        }

        let swtpm_filter = kosm_swtpm();
        for allowed in [libc::SYS_select, libc::SYS_arch_prctl, libc::SYS_getrlimit] {
            assert!(has_allow(&swtpm_filter, allowed), "kosm_swtpm(x86_64) must retain {allowed}");
        }
        for denied in [libc::SYS_fork, libc::SYS_vfork, libc::SYS_chmod, libc::SYS_fchmodat2] {
            assert!(!has_allow(&swtpm_filter, denied), "kosm_swtpm(x86_64) must still deny {denied}");
        }
    }
}
