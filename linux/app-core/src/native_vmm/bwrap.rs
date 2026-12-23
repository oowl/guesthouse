// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The VMM inside bubblewrap.

use super::*;

pub(super) fn apparmor_restricts_unprivileged_userns() -> bool {
    fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
        .is_ok_and(|s| s.trim() == "1")
}

pub(super) fn find_bwrap() -> Option<PathBuf> {
    for candidate in ["/usr/bin/bwrap", "/bin/bwrap"] {
        let path = Path::new(candidate);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    None
}

impl NativeVmmLaunchPlan {
    /// Wrap the native `guesthouse-vmm` launch in `bwrap` (`user`/`net`/`ipc`/`uts`/`cgroup`
    /// namespaces) for hosts such as Ubuntu 24.04/26.04 where AppArmor restricts direct
    /// `unshare(CLONE_NEWUSER)` by unconfined binaries while permitting `/usr/bin/bwrap`.
    ///
    /// Appends `--no-namespaces 1` to the inner `guesthouse-vmm` invocation so it proceeds
    /// straight into `vmm_strict` (zero-grant Landlock + seccomp + `PR_SET_DUMPABLE=0`) without
    /// attempting a nested user namespace.
    pub(super) fn wrap_in_bwrap(&mut self, bwrap: &Path, run_dir: &Path) {
        const BASE_NS: &[&str] = &[
            "--unshare-user",
            "--unshare-net",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/sbin",
            "/sbin",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--ro-bind-try",
            "/etc/ld.so.cache",
            "/etc/ld.so.cache",
            "--ro-bind-try",
            "/nix/store",
            "/nix/store",
            "--ro-bind-try",
            "/run/current-system/sw",
            "/run/current-system/sw",
            "--dev-bind",
            "/dev/kvm",
            "/dev/kvm",
            "--dev-bind",
            "/dev/null",
            "/dev/null",
            "--dev-bind",
            "/dev/zero",
            "/dev/zero",
            "--dev-bind",
            "/dev/urandom",
            "/dev/urandom",
        ];

        let mut bwrap_args: Vec<String> = BASE_NS.iter().map(|s| (*s).to_owned()).collect();
        let mut seen = BTreeSet::new();
        let mut push_bind = |kind: &str, path: &Path| {
            if !path.is_absolute()
                || path.starts_with("/usr")
                || path.starts_with("/proc")
                || path.starts_with("/dev")
                || path.starts_with("/sys")
            {
                return;
            }
            let text = path.display().to_string();
            if seen.insert((kind == "--bind-try", text.clone())) {
                bwrap_args.push(kind.to_owned());
                bwrap_args.push(text.clone());
                bwrap_args.push(text);
            }
        };

        push_bind("--ro-bind-try", &self.program);
        push_bind("--bind-try", run_dir);

        let mut i = 0;
        while i + 1 < self.args.len() {
            let flag = self.args[i].as_str();
            let val = self.args[i + 1].as_str();
            match flag {
                "--code" | "--kernel" | "--initrd" | "--cdrom" | "--answer-disc" => {
                    push_bind("--ro-bind-try", Path::new(val));
                    i += 2;
                }
                "--vars" | "--disk" => {
                    push_bind("--bind-try", Path::new(val));
                    i += 2;
                }
                "--fw-cfg-file" => {
                    if let Some((_, file)) = val.split_once('=') {
                        push_bind("--ro-bind-try", Path::new(file));
                    }
                    i += 2;
                }
                "--disk-spec" => {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(val)
                        && let Some(path) = parsed.get("path").and_then(|v| v.as_str())
                    {
                        let ro = parsed.get("read_only").and_then(|v| v.as_bool()).unwrap_or(false);
                        push_bind(if ro { "--ro-bind-try" } else { "--bind-try" }, Path::new(path));
                    }
                    i += 2;
                }
                _ => i += 1,
            }
        }

        bwrap_args.push("--".to_owned());
        bwrap_args.push(self.program.display().to_string());
        bwrap_args.extend(self.args.iter().cloned());
        if !self.args.iter().any(|arg| arg == "--no-namespaces") {
            bwrap_args.push("--no-namespaces".to_owned());
            bwrap_args.push("1".to_owned());
        }
        self.program = bwrap.to_path_buf();
        self.args = bwrap_args;
    }
}
