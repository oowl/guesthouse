// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The network helper.

use super::*;

pub(super) fn parse_mac(v: &str) -> Result<[u8; 6], String> {
    let parts: Vec<&str> = v.split(':').collect();
    if parts.len() != 6 {
        return Err(format!("invalid --mac '{v}'"));
    }
    let mut out = [0u8; 6];
    for (slot, part) in out.iter_mut().zip(parts) {
        *slot = u8::from_str_radix(part, 16).map_err(|_| format!("invalid --mac '{v}'"))?;
    }
    Ok(out)
}

pub(super) fn parse_hostfwd(spec: &str) -> Result<NetHostFwd, String> {
    let parts: Vec<&str> = spec.split(':').collect();
    match parts.as_slice() {
        [proto, h, g] if *proto == "tcp" || *proto == "udp" => Ok(NetHostFwd {
            host_port: h.parse().map_err(|_| format!("invalid host port '{h}'"))?,
            guest_port: g.parse().map_err(|_| format!("invalid guest port '{g}'"))?,
            udp: *proto == "udp",
        }),
        _ => Err(format!("invalid --hostfwd '{spec}'")),
    }
}

pub(super) fn parse_guestfwd(spec: &str) -> Result<NetGuestFwd, String> {
    let mut parts = spec.splitn(3, ':');
    let ip_s = parts.next().ok_or_else(|| format!("invalid --guestfwd '{spec}'"))?;
    let port_s = parts.next().ok_or_else(|| format!("invalid --guestfwd '{spec}'"))?;
    let path_s = parts.next().ok_or_else(|| format!("invalid --guestfwd '{spec}'"))?;
    let ip: Ipv4Addr = ip_s.parse().map_err(|_| format!("invalid --guestfwd IP '{ip_s}'"))?;
    let port: u16 = port_s.parse().map_err(|_| format!("invalid --guestfwd port '{port_s}'"))?;
    if port == 0 || path_s.is_empty() {
        return Err(format!("invalid --guestfwd '{spec}'"));
    }
    Ok(NetGuestFwd { guest_ipv4: ip.to_bits(), guest_port: port, unix_path: PathBuf::from(path_s) })
}

pub(super) fn validate_and_adopt_tap_fd(raw_fd: RawFd) -> Result<OwnedFd, String> {
    if raw_fd < 3 {
        return Err(format!("net-helper: --tap-fd {raw_fd} must be >= 3"));
    }
    // SAFETY: `F_GETFD` probes whether `raw_fd` is a valid open descriptor without mutating it.
    if unsafe { libc::fcntl(raw_fd, libc::F_GETFD) } < 0 {
        return Err(format!(
            "net-helper: --tap-fd {raw_fd} is not a valid open descriptor: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: zeroed `stat` is valid output storage for `fstat`.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(raw_fd, &mut st) } < 0 {
        return Err(format!(
            "net-helper: fstat(--tap-fd {raw_fd}) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `raw_fd` was validated as an open inherited descriptor >= 3 owned by this helper.
    Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
}

#[cfg(target_arch = "x86_64")]
fn obtain_tap_from_bridge_helper(helper: &Path, bridge: &str) -> Result<OwnedFd, String> {
    // Reserve an exclusive unused descriptor slot >= 3 so `guesthouse_jail::launch::open_tap`
    // (`dup2`) atomically replaces it without colliding with any live descriptor.
    // SAFETY: `eventfd` takes scalar args and returns a fresh descriptor or -1.
    let raw_slot = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    if raw_slot < 0 {
        return Err(format!("reserve TAP fd slot: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `raw_slot` was just created by `eventfd`.
    let slot_fd = unsafe { OwnedFd::from_raw_fd(raw_slot) };
    let target_fd = slot_fd.as_raw_fd();
    debug_assert!(target_fd >= 3);

    let tap = guesthouse_jail::launch::Tap {
        helper: helper.to_path_buf(),
        bridge: bridge.to_owned(),
        fd: target_fd,
    };
    guesthouse_jail::launch::open_tap(&tap)
        .map_err(|e| format!("bridge helper '{}' for '{}': {e}", helper.display(), bridge))?;
    // `open_tap` replaced `target_fd` via `dup2` (clearing `FD_CLOEXEC`); re-enable `FD_CLOEXEC`
    // immediately so the adopted TAP FD never leaks across any unexpected exec.
    // SAFETY: `target_fd` is owned by `slot_fd`.
    if unsafe { libc::fcntl(target_fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(format!("set FD_CLOEXEC on bridge-helper TAP fd: {}", std::io::Error::last_os_error()));
    }
    Ok(slot_fd)
}

#[cfg(not(target_arch = "x86_64"))]
fn obtain_tap_from_bridge_helper(_helper: &Path, _bridge: &str) -> Result<OwnedFd, String> {
    Err("net-helper: --bridge-helper requires x86_64 guesthouse-jail support".to_owned())
}

/// What the command line says of the guest's reach, before the host is asked for the interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ReachArgs {
    Anywhere,
    HostOnly,
    OnlyThrough { interface: String, ipv6: bool, dns: IpAddr },
}

impl ReachArgs {
    pub(super) fn look_up(self) -> Result<Reach, String> {
        Ok(match self {
            Self::Anywhere => Reach::Anywhere,
            Self::HostOnly => Reach::HostOnly,
            Self::OnlyThrough { interface, ipv6, dns } => Reach::OnlyThrough(OnlyThrough {
                interface: OutboundInterface::find(&interface)
                    .map_err(|e| format!("net-helper: --only-through: {e}"))?,
                ipv6,
                dns,
            }),
        })
    }
}

pub(super) struct NetHelperArgs {
    pub(super) socket_path: PathBuf,
    pub(super) net: NetConfig,
    pub(super) reach: ReachArgs,
    pub(super) bridge_interface: Option<String>,
    pub(super) tap_fd_num: Option<RawFd>,
    pub(super) bridge_helper: Option<PathBuf>,
    pub(super) require_sandbox: bool,
    pub(super) detached: bool,
}

pub(super) fn parse_net_helper_args(args: &[String]) -> Result<NetHelperArgs, String> {
    let mut socket_path = PathBuf::new();
    let mut net = NetConfig::default();
    let mut bridge_interface: Option<String> = None;
    let mut tap_fd_num: Option<RawFd> = None;
    let mut bridge_helper: Option<PathBuf> = None;
    let mut restrict = false;
    let mut only_through: Option<String> = None;
    let mut dns: Option<IpAddr> = None;
    let mut ipv6: Option<bool> = None;
    let mut require_sandbox = true;
    let mut detached = false;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--sock" | "--socket" => socket_path = PathBuf::from(next_val(arg, &mut it)?),
            "--mac" => net.mac = parse_mac(next_val("--mac", &mut it)?)?,
            "--queues" => {
                let v = next_val("--queues", &mut it)?;
                net.num_queues = v.parse::<u16>().map_err(|_| format!("invalid --queues '{v}'"))?.clamp(1, 4);
            }
            "--mtu" => {
                let v = next_val("--mtu", &mut it)?;
                net.mtu = v.parse().map_err(|_| format!("invalid --mtu '{v}'"))?;
            }
            "--host-loopback" => {
                net.host_loopback = parse_bool("--host-loopback", next_val("--host-loopback", &mut it)?)?;
            }
            "--bridge" | "--bridge-interface" => {
                let v = next_val(arg, &mut it)?.trim();
                if v.is_empty() {
                    return Err(format!("net-helper: {arg} must not be empty"));
                }
                bridge_interface = Some(v.to_owned());
            }
            "--tap-fd" => {
                let v = next_val("--tap-fd", &mut it)?;
                let fd: RawFd = v.parse().map_err(|_| format!("invalid --tap-fd '{v}'"))?;
                tap_fd_num = Some(fd);
            }
            "--bridge-helper" => {
                let v = next_val("--bridge-helper", &mut it)?;
                if v.is_empty() {
                    return Err("net-helper: --bridge-helper must not be empty".to_owned());
                }
                bridge_helper = Some(PathBuf::from(v));
            }
            "--hostfwd" => net.host_fwds.push(parse_hostfwd(next_val("--hostfwd", &mut it)?)?),
            "--guestfwd" => net.guest_fwds.push(parse_guestfwd(next_val("--guestfwd", &mut it)?)?),
            "--restrict" => restrict = parse_bool("--restrict", next_val("--restrict", &mut it)?)?,
            "--only-through" => {
                let v = next_val("--only-through", &mut it)?;
                if v.is_empty() || v.len() >= libc::IFNAMSIZ {
                    return Err(format!("invalid --only-through '{v}'"));
                }
                only_through = Some(v.to_owned());
            }
            "--dns" => {
                let v = next_val("--dns", &mut it)?;
                dns = Some(v.parse().map_err(|_| format!("invalid --dns '{v}'"))?);
            }
            "--ipv6" => ipv6 = Some(parse_bool("--ipv6", next_val("--ipv6", &mut it)?)?),
            "--require-sandbox" => {
                require_sandbox = parse_bool("--require-sandbox", next_val("--require-sandbox", &mut it)?)?;
            }
            "--detached" | "--no-pdeathsig" => detached = true,
            other => return Err(format!("net-helper: unknown flag '{other}'")),
        }
    }
    if socket_path.as_os_str().is_empty() {
        return Err("net-helper requires --sock/--socket <path>".to_owned());
    }
    if tap_fd_num.is_some() && bridge_helper.is_some() {
        return Err("net-helper: --tap-fd and --bridge-helper are mutually exclusive".to_owned());
    }
    if bridge_helper.is_some() && bridge_interface.is_none() {
        return Err("net-helper: --bridge-helper requires --bridge/--bridge-interface <ifname>".to_owned());
    }
    let limited = restrict || only_through.is_some();
    if limited && (tap_fd_num.is_some() || bridge_interface.is_some() || net.host_loopback) {
        return Err(
            "net-helper: --restrict and --only-through go with neither a bridge nor --host-loopback 1"
                .to_owned(),
        );
    }
    if restrict && !net.guest_fwds.is_empty() {
        // Its jail has no `connect`, which is what makes the promise hold.
        return Err("net-helper: --restrict 1 does not go with --guestfwd".to_owned());
    }
    let reach = match (restrict, only_through, dns) {
        (true, Some(_), _) => {
            return Err("net-helper: --restrict and --only-through are mutually exclusive".to_owned());
        }
        (_, None, Some(_)) => return Err("net-helper: --dns requires --only-through".to_owned()),
        (_, None, None) if ipv6.is_some() => {
            return Err("net-helper: --ipv6 requires --only-through".to_owned());
        }
        (true, None, None) => ReachArgs::HostOnly,
        (false, None, None) => ReachArgs::Anywhere,
        // Falling back to the host's resolver would ask by the host's own route.
        (false, Some(_), None) => return Err("net-helper: --only-through requires --dns <ip>".to_owned()),
        (false, Some(interface), Some(dns)) => {
            ReachArgs::OnlyThrough { interface, ipv6: ipv6.unwrap_or(false), dns }
        }
    };
    Ok(NetHelperArgs {
        socket_path,
        net,
        reach,
        bridge_interface,
        tap_fd_num,
        bridge_helper,
        require_sandbox,
        detached,
    })
}

pub(super) fn run_net_helper(initial_ppid: libc::pid_t, args: &[String]) -> Result<(), String> {
    let NetHelperArgs {
        mut socket_path,
        mut net,
        reach,
        bridge_interface,
        tap_fd_num,
        bridge_helper,
        require_sandbox,
        detached,
    } = parse_net_helper_args(args)?;

    // Validate and adopt caller-supplied `--tap-fd` BEFORE allocating any descriptors
    // (including `ArmedSignalPipe::arm()`'s pipe FDs) so an uninherited `--tap-fd 3` or `4`
    // can never collide with or double-close internally opened descriptors.
    let adopted_tap = tap_fd_num.map(validate_and_adopt_tap_fd).transpose()?;

    socket_path = canonicalize_parent(socket_path);
    for fwd in &mut net.guest_fwds {
        fwd.unix_path = canonicalize_parent(std::mem::take(&mut fwd.unix_path));
    }
    let guestfwd_paths: Vec<PathBuf> = net.guest_fwds.iter().map(|g| g.unix_path.clone()).collect();
    let is_nat_mode = adopted_tap.is_none() && bridge_interface.is_none();
    let min_abi = if is_nat_mode && !guestfwd_paths.is_empty() { 9 } else { 4 };
    if is_nat_mode {
        for sock in &guestfwd_paths {
            validate_guestfwd_socket(sock)?;
        }
    }
    let apply_jail = should_jail("net-helper", require_sandbox, min_abi);
    #[cfg(target_arch = "x86_64")]
    if apply_jail && is_nat_mode && !guestfwd_paths.is_empty() {
        // `Grant::Socket` (`RESOLVE_UNIX`) is silently skipped on Landlock ABI < 9, so fail closed
        // before binding `net-sup.sock` whenever `--guestfwd` targets are configured under jail.
        check_guestfwd_landlock_abi(guesthouse_jail::landlock::abi())?;
    }

    if !detached && !arm_parent_death_signal(initial_ppid)? {
        return Ok(());
    }
    let sig_pipe = ArmedSignalPipe::arm()?;
    let reach = reach.look_up()?;
    let jailed_reach = reach.clone();
    let has_udp_hostfwd = net.host_fwds.iter().any(|fwd| fwd.udp);

    // Pre-bind `net-sup.sock` and acquire any TAP descriptor (via `--tap-fd`, `--bridge-helper`,
    // or `/dev/net/tun` for `--bridge`) or pre-bind `host_fwds` BEFORE entering confinement.
    let cfg = NetHelperConfig { socket_path, net, bridge_interface: bridge_interface.clone() };
    let bound = if let Some(owned_tap) = adopted_tap {
        BoundNetHelper::bind_with_tap(cfg, owned_tap)
            .map_err(|e| format!("bind net-helper (--tap-fd): {e}"))?
    } else if let Some(ref helper_path) = bridge_helper {
        let br = bridge_interface.as_deref().expect("checked above");
        let owned_tap = obtain_tap_from_bridge_helper(helper_path, br)?;
        BoundNetHelper::bind_with_tap(cfg, owned_tap)
            .map_err(|e| format!("bind net-helper (--bridge-helper): {e}"))?
    } else {
        BoundNetHelper::bind_with_reach(cfg, reach)
            .and_then(BoundNetHelper::with_forwards_until_exit)
            .map_err(|e| format!("bind net-helper: {e}"))?
    };

    if apply_jail {
        #[cfg(target_arch = "x86_64")]
        {
            use guesthouse_jail::{Grant, Network, Plan, Ports};

            let (plan, filter) = if bound.is_bridged() {
                // TAP/bridged mode performs all packet I/O strictly over the pre-opened TAP FD
                // and `net-sup.sock` — zero filesystem paths, zero host network sockets, and
                // zero `socket`/`connect`/`bind`/`listen` syscalls.
                (
                    Plan { paths: Vec::new(), network: Network::none() },
                    guesthouse_jail::filters::kosm_net_helper_bridged(),
                )
            } else if jailed_reach == Reach::HostOnly {
                // Every forward is accepted on a listener that's bound already, so this one can
                // open and connect no socket at all, like a bridged one. Only an answer to a UDP
                // forward names its address when it's sent.
                let udp_send = if has_udp_hostfwd { Ports::Any } else { Ports::none() };
                (
                    Plan { paths: Vec::new(), network: Network { udp_send, ..Network::none() } },
                    guesthouse_jail::filters::kosm_net_helper_bridged(),
                )
            } else {
                // NAT (`smoltcp`) mode: outbound TCP/UDP connections allowed; all hostfwds are
                // already bound so `tcp_bind` is denied while `udp_bind: Ports::Only(vec![0])`
                // permits kernel ephemeral auto-bind on outbound UDP `sendto`/`connect` on Linux
                // 7.3+ (Landlock ABI >= 10) while blocking explicit fixed-port binds; DNS
                // resolvers and `RLIMIT_NOFILE` were snapshotted in `BoundNetHelper::bind`, which
                // also opened the netlink sockets the host's addresses are followed with, so zero filesystem paths are needed except explicit
                // pre-existing `--guestfwd` Unix sockets (never falling back to their parent
                // directory).
                let mut nat_plan = Plan {
                    paths: Vec::new(),
                    network: Network {
                        tcp_bind: Ports::none(),
                        tcp_connect: Ports::Any,
                        udp_bind: Ports::Only(vec![0]),
                        udp_send: Ports::Any,
                    },
                };
                for sock in &guestfwd_paths {
                    validate_guestfwd_socket(sock)?;
                    nat_plan.grant(Grant::Socket, sock);
                }
                let filter = match (&jailed_reach, guestfwd_paths.is_empty()) {
                    (Reach::OnlyThrough(only), no_guestfwd) => {
                        guesthouse_jail::filters::kosm_net_helper_only_through(only.ipv6, !no_guestfwd)
                    }
                    (_, true) => guesthouse_jail::filters::kosm_net_helper(),
                    (_, false) => guesthouse_jail::filters::kosm_net_helper_with_guestfwd(),
                };
                (nat_plan, filter)
            };
            apply_landlock_and_seccomp("net-helper", min_abi, &plan, &filter)?;
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = (&guestfwd_paths, &jailed_reach, has_udp_hostfwd);
            fail_unsupported_arch("net-helper")?;
        }
    }

    let stop = bound.stop_handle();
    let _sig = sig_pipe.start_relay(move || stop.stop())?;
    bound.run().map_err(|e| format!("run net-helper: {e}"))
}

pub(super) fn validate_guestfwd_socket(sock: &Path) -> Result<(), String> {
    use std::os::unix::fs::FileTypeExt;

    let meta = std::fs::symlink_metadata(sock).map_err(|e| {
        format!(
            "net-helper: --guestfwd target '{}' must already exist as a Unix socket before confinement: {e}",
            sock.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!("net-helper: --guestfwd target '{}' must not be a symlink", sock.display()));
    }
    if !meta.file_type().is_socket() {
        return Err(format!("net-helper: --guestfwd target '{}' is not a Unix socket", sock.display()));
    }
    Ok(())
}
