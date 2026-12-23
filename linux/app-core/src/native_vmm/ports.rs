// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The ports of the host that reach the guest.

use super::*;

fn allocate_tcp_port(taken: &mut HashSet<(Protocol, u16)>, held: &mut Vec<TcpListener>) -> Result<u16> {
    for _ in 0..PORT_ALLOC_ATTEMPTS {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|err| {
            Failure(format!("Could not allocate a loopback TCP port for native VMM forwarding: {err}"))
        })?;
        let port = listener
            .local_addr()
            .map_err(|err| Failure(format!("Could not read allocated loopback TCP port: {err}")))?
            .port();
        if port != 0 && taken.insert((Protocol::Tcp, port)) {
            held.push(listener);
            return Ok(port);
        }
        held.push(listener);
    }
    Err(Failure::new("Could not allocate an unused loopback TCP port for native VMM forwarding."))
}

fn allocate_udp_port(taken: &mut HashSet<(Protocol, u16)>, held: &mut Vec<UdpSocket>) -> Result<u16> {
    for _ in 0..PORT_ALLOC_ATTEMPTS {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|err| {
            Failure(format!("Could not allocate a loopback UDP port for native VMM forwarding: {err}"))
        })?;
        let port = socket
            .local_addr()
            .map_err(|err| Failure(format!("Could not read allocated loopback UDP port: {err}")))?
            .port();
        if port != 0 && taken.insert((Protocol::Udp, port)) {
            held.push(socket);
            return Ok(port);
        }
        held.push(socket);
    }
    Err(Failure::new("Could not allocate an unused loopback UDP port for native VMM forwarding."))
}

/// Allocates the full host-to-guest forward table, the same in every network mode: user-configured
/// forwards first (matching `nic.rs::private_link()`), per-slot Ubuntu SSH (`ssh_port(plan.slot) ->
/// 22`) for `Boot::Ubuntu(_)`, followed by ephemeral loopback ports for private guest services
/// (Windows guest agent, files helper, app windows, remote view UDP, and plugin TCP ports).
pub(super) fn allocate_native_forwards(plan: &VmPlan, is_windows: bool) -> Result<Vec<NativeForward>> {
    let mut forwards = Vec::new();
    let mut taken_host = HashSet::new();
    let mut private_guest = HashSet::new();

    // User forwards come first (excluding UDP remoteman port when remote view owns it).
    for item in &plan.network.forwards {
        if plan.remote_view_forward
            && item.protocol == Protocol::Udp
            && item.guest == u32::from(REMOTEMAN_PORT)
        {
            continue;
        }
        let Ok(host_port) = u16::try_from(item.host) else { continue };
        let Ok(guest_port) = u16::try_from(item.guest) else { continue };
        if host_port == 0 || guest_port == 0 {
            continue;
        }
        taken_host.insert((item.protocol, host_port));
        forwards.push(NativeForward { protocol: item.protocol, host_port, guest_port });
    }

    // Reserve and emit the slot's SSH port for Ubuntu guests so ephemeral ports never collide.
    if matches!(plan.boot, Boot::Ubuntu(_)) {
        let host_port = ssh_port(plan.slot);
        if host_port != 0 && taken_host.insert((Protocol::Tcp, host_port)) {
            forwards.push(NativeForward { protocol: Protocol::Tcp, host_port, guest_port: GUEST_SSH_PORT });
        }
    }

    // Hold all ephemeral listeners alive across the batch so the kernel assigns distinct ports.
    let mut held_tcp = Vec::new();
    let mut held_udp = Vec::new();

    let mut add_private = |protocol: Protocol, guest_port: u16| -> Result<()> {
        if !private_guest.insert((protocol, guest_port)) {
            return Ok(());
        }
        let host_port = match protocol {
            Protocol::Tcp => allocate_tcp_port(&mut taken_host, &mut held_tcp)?,
            Protocol::Udp => allocate_udp_port(&mut taken_host, &mut held_udp)?,
        };
        forwards.push(NativeForward { protocol, host_port, guest_port });
        Ok(())
    };

    if is_windows {
        add_private(Protocol::Tcp, GUEST_AGENT_PORT)?;
    }
    if plan.files_forward {
        add_private(Protocol::Tcp, GUEST_FILES_PORT)?;
    }
    if plan.app_windows_forward {
        add_private(Protocol::Tcp, GUEST_APP_WINDOWS_PORT)?;
    }
    if plan.remote_view_forward {
        add_private(Protocol::Udp, REMOTEMAN_PORT)?;
    }
    let plugin_tcp_ports: BTreeSet<u16> = plan
        .plugin_ports
        .iter()
        .filter(|planned| planned.port.kind == PortKind::Tcp)
        .filter_map(|planned| planned.port.guest)
        .collect();
    for guest_port in plugin_tcp_ports {
        add_private(Protocol::Tcp, guest_port)?;
    }

    drop(held_tcp);
    drop(held_udp);
    Ok(forwards)
}
