// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::net::*;
use super::*;

#[test]
fn parses_net_flags_and_rejects_invalid_tap_fds() {
    assert_eq!(parse_mac("52:54:00:aa:bb:cc").unwrap(), [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc]);
    assert!(parse_mac("not-a-mac").is_err());
    assert_eq!(
        parse_hostfwd("tcp:8080:80").unwrap(),
        NetHostFwd { host_port: 8080, guest_port: 80, udp: false }
    );
    assert_eq!(
        parse_hostfwd("udp:5353:53").unwrap(),
        NetHostFwd { host_port: 5353, guest_port: 53, udp: true }
    );
    assert!(parse_hostfwd("icmp:1:2").is_err());
    let gf = parse_guestfwd("10.0.2.100:80:/tmp/webdav.sock").unwrap();
    assert_eq!(gf.guest_ipv4, Ipv4Addr::new(10, 0, 2, 100).to_bits());
    assert_eq!(gf.guest_port, 80);
    assert_eq!(gf.unix_path, PathBuf::from("/tmp/webdav.sock"));
    assert!(parse_guestfwd("10.0.2.100:0:/tmp/webdav.sock").is_err());

    for bad in [-1, 0, 1, 2, 999_999] {
        assert!(validate_and_adopt_tap_fd(bad).is_err(), "fd {bad} must be rejected");
    }
}

#[test]
fn the_guests_reach_is_read_and_contradictions_are_refused() {
    let parse = |extra: &str| {
        let words = format!("--socket /run/net.sock {extra}");
        let words: Vec<String> = words.split_whitespace().map(str::to_owned).collect();
        parse_net_helper_args(&words).map(|args| args.reach)
    };
    assert_eq!(parse(""), Ok(ReachArgs::Anywhere));
    assert_eq!(parse("--restrict 0"), Ok(ReachArgs::Anywhere));
    assert_eq!(parse("--restrict 1 --hostfwd tcp:1:2"), Ok(ReachArgs::HostOnly));
    let held =
        |ipv6| ReachArgs::OnlyThrough { interface: "wg0".into(), ipv6, dns: IpAddr::from([10, 64, 0, 1]) };
    assert_eq!(parse("--only-through wg0 --dns 10.64.0.1"), Ok(held(false)), "IPv6 only when told");
    assert_eq!(parse("--only-through wg0 --dns 10.64.0.1 --ipv6 1"), Ok(held(true)));

    for refused in [
        "--only-through wg0",
        "--only-through wg0 --dns nobody",
        "--only-through a-name-too-long-for-linux --dns 10.64.0.1",
        "--dns 10.64.0.1",
        "--ipv6 0",
        "--restrict 1 --dns 10.64.0.1",
        "--restrict 1 --only-through wg0 --dns 10.64.0.1",
        "--restrict 1 --bridge br0",
        "--restrict 1 --host-loopback 1",
        "--restrict 1 --guestfwd 10.0.2.4:80:/run/share.sock",
        "--only-through wg0 --dns 10.64.0.1 --bridge br0",
        "--only-through wg0 --dns 10.64.0.1 --tap-fd 9",
        "--only-through wg0 --dns 10.64.0.1 --host-loopback 1",
    ] {
        assert!(parse(refused).is_err(), "{refused}");
    }
    let missing =
        ReachArgs::OnlyThrough { interface: "no-such0".into(), ipv6: false, dns: [10, 64, 0, 1].into() };
    assert!(missing.look_up().unwrap_err().contains("no-such0 is not there"));
}

#[test]
fn validate_guestfwd_socket_requires_existing_non_symlink_socket() {
    let dir = std::env::temp_dir().join(format!("gh-guestfwd-val-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let missing = dir.join("missing.sock");
    assert!(validate_guestfwd_socket(&missing).is_err());

    let regular = dir.join("not-a-sock.txt");
    std::fs::write(&regular, b"hi").unwrap();
    assert!(validate_guestfwd_socket(&regular).is_err());

    let sock = dir.join("target.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    assert!(validate_guestfwd_socket(&sock).is_ok());

    let link = dir.join("link.sock");
    std::os::unix::fs::symlink(&sock, &link).unwrap();
    assert!(validate_guestfwd_socket(&link).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn usb_helper_landlock_plan_grants_only_usb_bus_when_present() {
    use guesthouse_jail::{Grant, Network};

    let dir = std::env::temp_dir().join(format!("gh-usb-plan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let missing = build_usb_helper_landlock_plan(&dir.join("no-usb-bus"));
    assert!(missing.paths.is_empty());
    assert_eq!(missing.network, Network::none());

    let usb_root = dir.join("usb");
    std::fs::create_dir_all(&usb_root).unwrap();
    let real_usb = std::fs::canonicalize(&usb_root).unwrap();
    let present = build_usb_helper_landlock_plan(&usb_root);
    assert_eq!(present.network, Network::none());
    assert_eq!(present.paths, [(Grant::Device, real_usb)]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn detached_and_no_pdeathsig_flags_parse_across_all_linux_helpers() {
    let own = |slice: &[&str]| -> Vec<String> { slice.iter().map(|s| (*s).to_owned()).collect() };

    assert!(USAGE.contains("--detached"));
    assert!(USAGE.contains("--no-pdeathsig"));

    // fs-supervisor
    let fs_def = parse_fs_supervisor_args(&own(&["--sock", "/run/fs.sock", "--share", "/tmp"])).unwrap();
    assert!(!fs_def.detached);
    for flag in ["--detached", "--no-pdeathsig"] {
        let parsed =
            parse_fs_supervisor_args(&own(&["--sock", "/run/fs.sock", "--share", "/tmp", flag])).unwrap();
        assert!(parsed.detached, "fs-supervisor must accept {flag}");
    }

    // audio-helper
    let aud_def = parse_audio_helper_args(&own(&["--socket", "/run/audio.sock"])).unwrap();
    assert!(!aud_def.detached);
    for flag in ["--detached", "--no-pdeathsig"] {
        let parsed = parse_audio_helper_args(&own(&["--socket", "/run/audio.sock", flag])).unwrap();
        assert!(parsed.detached, "audio-helper must accept {flag}");
    }

    // net-helper
    let net_def = parse_net_helper_args(&own(&["--socket", "/run/net.sock"])).unwrap();
    assert!(!net_def.detached);
    for flag in ["--detached", "--no-pdeathsig"] {
        let parsed = parse_net_helper_args(&own(&["--socket", "/run/net.sock", flag])).unwrap();
        assert!(parsed.detached, "net-helper must accept {flag}");
    }

    // usb-helper
    assert_eq!(
        parse_usb_helper_args(&own(&["--socket", "/run/usb.sock"])).unwrap(),
        UsbHelperArgs::Run {
            socket_path: PathBuf::from("/run/usb.sock"),
            require_sandbox: true,
            detached: false,
        }
    );
    for flag in ["--detached", "--no-pdeathsig"] {
        assert_eq!(
            parse_usb_helper_args(&own(&["--socket", "/run/usb.sock", flag])).unwrap(),
            UsbHelperArgs::Run {
                socket_path: PathBuf::from("/run/usb.sock"),
                require_sandbox: true,
                detached: true,
            },
            "usb-helper must accept {flag}"
        );
    }
    assert_eq!(
        parse_usb_helper_args(&own(&["--socket", "/run/usb.sock", "--require-sandbox", "0"])).unwrap(),
        UsbHelperArgs::Run {
            socket_path: PathBuf::from("/run/usb.sock"),
            require_sandbox: false,
            detached: false,
        }
    );

    assert!(
        !parse_fs_supervisor_args(&own(&[
            "--sock",
            "/run/fs.sock",
            "--share",
            "/tmp",
            "--require-sandbox",
            "0",
        ]))
        .unwrap()
        .require_sandbox
    );
    assert!(
        !parse_audio_helper_args(&own(&["--socket", "/run/audio.sock", "--require-sandbox", "0"]))
            .unwrap()
            .require_sandbox
    );
    assert!(
        !parse_net_helper_args(&own(&["--socket", "/run/net.sock", "--require-sandbox", "0"]))
            .unwrap()
            .require_sandbox
    );

    #[cfg(target_arch = "x86_64")]
    {
        for abi in [0, 4, 6, 8] {
            assert!(check_guestfwd_landlock_abi(abi).is_err(), "ABI {abi} must fail for --guestfwd");
        }
        for abi in [9, 10, 11] {
            assert!(check_guestfwd_landlock_abi(abi).is_ok(), "ABI {abi} must pass for --guestfwd");
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn the_sound_helper_reaches_the_sound_and_no_folder_of_the_users() {
    use guesthouse_jail::{Grant, Network};

    let socket = PathBuf::from("/run/user/1000/pipewire-0");
    let plan = sound_helper_plan(Some(socket.clone()));
    assert_eq!(plan.network, Network::none());
    assert_eq!(plan.paths.last(), Some(&(Grant::Socket, socket)));
    let is_reading = |grant| matches!(grant, Grant::Read | Grant::Run);
    let others = &plan.paths[..plan.paths.len() - 1];
    assert!(others.iter().all(|(grant, path)| {
        is_reading(*grant)
            && ["/usr", "/etc", "/nix/store", "/run/current-system", "/run/opengl-driver"]
                .iter()
                .any(|system| path.starts_with(system))
    }));
    assert_eq!(sound_helper_plan(None).paths, others);
}
