// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The host's addresses as they are now, for a NAT helper on Linux that is confined and can open no
//! socket to ask for them. Both sockets here are opened before that, to the kernel and nobody else.
//!
//! The kernel says that an address is new before it takes a connection to it, so a check that looks
//! here first never lets a guest through to one that has just come.

use super::egress::{HostIpSnapshot, directed_broadcast_v4, subnet_router_anycast_v6};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const MESSAGE_HEADER: usize = 16;
/// `struct ifaddrmsg`: family, prefix length, flags, scope, and the interface's index.
const ADDRESS_HEADER: usize = 8;
const ATTRIBUTE_HEADER: usize = 4;
/// The most the kernel gives in one read of a list.
const MOST_READ: usize = 32 * 1024;
/// More than any host has addresses for, so that a list without end isn't followed.
const MOST_READS: usize = 4096;
/// How often a list is asked for that changed while it was read.
const MOST_TRIES: usize = 8;

pub(super) struct AddressWatch {
    /// Gets a message for each address that comes or goes.
    news: OwnedFd,
    /// Asks for all of them.
    ask: OwnedFd,
}

fn netlink(groups: libc::c_int) -> io::Result<OwnedFd> {
    let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: `socket` takes only scalar arguments.
    let raw = unsafe { libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_ROUTE) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was just returned by `socket`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: a zeroed `sockaddr_nl` is valid.
    let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    address.nl_groups = groups as u32;
    // SAFETY: `address` is a readable `sockaddr_nl` of the length given.
    let rc = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const address).cast(),
            size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc == 0 { Ok(fd) } else { Err(io::Error::last_os_error()) }
}

fn read(fd: &OwnedFd, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: `buffer` is writable for its length.
        let count = unsafe { libc::recv(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0) };
        if count >= 0 {
            return Ok(count as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

impl AddressWatch {
    pub(super) fn open() -> io::Result<Self> {
        Ok(Self { news: netlink(libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_IPV6_IFADDR)?, ask: netlink(0)? })
    }

    /// Whether an address may have come or gone since the last time.
    pub(super) fn changed(&self) -> bool {
        let mut any = false;
        let mut news = [0u8; 4096];
        for _ in 0..MOST_READS {
            match read(&self.news, &mut news) {
                Ok(_) => any = true,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return any,
                // There was more than the socket holds.
                Err(_) => any = true,
            }
        }
        true
    }

    pub(super) fn addresses(&self) -> io::Result<HostIpSnapshot> {
        let mut buffer = vec![0u8; MOST_READ];
        for number in 1..=MOST_TRIES as u32 {
            // What an earlier try left behind keeps the kernel from starting over.
            while read(&self.ask, &mut buffer).is_ok() {}
            let mut request = [0u8; MESSAGE_HEADER + ADDRESS_HEADER];
            request[..4].copy_from_slice(&((MESSAGE_HEADER + ADDRESS_HEADER) as u32).to_ne_bytes());
            request[4..6].copy_from_slice(&libc::RTM_GETADDR.to_ne_bytes());
            let flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
            request[6..8].copy_from_slice(&flags.to_ne_bytes());
            request[8..12].copy_from_slice(&number.to_ne_bytes());
            // SAFETY: `request` is readable for its length.
            let sent = unsafe { libc::send(self.ask.as_raw_fd(), request.as_ptr().cast(), request.len(), 0) };
            if sent != request.len() as isize {
                return Err(io::Error::last_os_error());
            }
            let mut list = AddressList::default();
            for _ in 0..MOST_READS {
                let count = read(&self.ask, &mut buffer)?;
                if list.take(&buffer[..count])? {
                    break;
                }
            }
            if list.complete && !list.changed_meanwhile {
                return Ok(list.found);
            }
        }
        Err(io::Error::other("the host's addresses don't hold still"))
    }
}

#[derive(Default)]
struct AddressList {
    found: HostIpSnapshot,
    complete: bool,
    changed_meanwhile: bool,
}

fn word(bytes: &[u8], at: usize) -> usize {
    bytes.get(at..at + 4).map_or(0, |word| u32::from_ne_bytes(word.try_into().expect("four bytes")) as usize)
}

fn half(bytes: &[u8], at: usize) -> u16 {
    bytes.get(at..at + 2).map_or(0, |half| u16::from_ne_bytes(half.try_into().expect("two bytes")))
}

fn cut_short() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "a netlink message is cut short")
}

impl AddressList {
    /// Takes the messages of one read, and says whether that was the last one.
    fn take(&mut self, mut bytes: &[u8]) -> io::Result<bool> {
        while !bytes.is_empty() {
            let length = word(bytes, 0);
            let message = bytes.get(MESSAGE_HEADER..length).ok_or_else(cut_short)?;
            self.changed_meanwhile |= half(bytes, 6) & libc::NLM_F_DUMP_INTR as u16 != 0;
            match half(bytes, 4) {
                libc::RTM_NEWADDR => self.add(message)?,
                kind if kind == libc::NLMSG_DONE as u16 => {
                    self.complete = true;
                    return Ok(true);
                }
                kind if kind == libc::NLMSG_ERROR as u16 => {
                    let code = message.first_chunk().map_or(0, |code| i32::from_ne_bytes(*code));
                    return Err(io::Error::from_raw_os_error(code.saturating_neg()));
                }
                _ => {}
            }
            bytes = bytes.get(length.next_multiple_of(4)..).unwrap_or_default();
        }
        Ok(false)
    }

    fn add(&mut self, message: &[u8]) -> io::Result<()> {
        let (&[family, prefix, ..], Some(mut rest)) =
            (message.first_chunk::<ADDRESS_HEADER>().ok_or_else(cut_short)?, message.get(ADDRESS_HEADER..))
        else {
            return Err(cut_short());
        };
        // On a point-to-point link the address is the peer's, and the local one is this host's.
        let (mut address, mut local, mut broadcast) = (None, None, None);
        while !rest.is_empty() {
            let length = usize::from(half(rest, 0));
            let value = rest.get(ATTRIBUTE_HEADER..length).ok_or_else(cut_short)?;
            match half(rest, 2) {
                libc::IFA_ADDRESS => address = Some(value),
                libc::IFA_LOCAL => local = Some(value),
                libc::IFA_BROADCAST => broadcast = Some(value),
                _ => {}
            }
            rest = rest.get(length.next_multiple_of(4)..).unwrap_or_default();
        }
        let Some(own) = local.or(address) else { return Ok(()) };
        if i32::from(family) == libc::AF_INET {
            let ip = Ipv4Addr::from(*own.first_chunk::<4>().ok_or_else(cut_short)?);
            let mask = u32::MAX.checked_shl(32 - u32::from(prefix.min(32))).unwrap_or(0);
            self.found.v4.push(ip);
            self.found.bcast_v4.extend(directed_broadcast_v4(ip, Ipv4Addr::from(mask)));
            let told =
                broadcast.and_then(|bytes| bytes.first_chunk::<4>()).map(|bytes| Ipv4Addr::from(*bytes));
            self.found.bcast_v4.extend(told.filter(|ip| !ip.is_unspecified()));
        } else if i32::from(family) == libc::AF_INET6 {
            let ip = Ipv6Addr::from(*own.first_chunk::<16>().ok_or_else(cut_short)?);
            self.found.v6.push(ip);
            self.found.anycast_v6.extend(subnet_router_anycast_v6(ip, prefix.into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::egress::{EgressPolicy, snapshot_host_ips};
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn the_kernel_s_own_list_is_the_one_the_c_library_gives() {
        let sets = |snapshot: HostIpSnapshot| {
            let v4: BTreeSet<_> = snapshot.v4.into_iter().collect();
            let v6: BTreeSet<_> = snapshot.v6.into_iter().collect();
            let broadcasts: BTreeSet<_> = snapshot.bcast_v4.into_iter().collect();
            let anycasts: BTreeSet<_> = snapshot.anycast_v6.into_iter().collect();
            (v4, v6, broadcasts, anycasts)
        };
        let watch = AddressWatch::open().unwrap();
        let asked = sets(watch.addresses().unwrap());
        assert!(asked.0.contains(&Ipv4Addr::LOCALHOST), "{asked:?}");
        assert_eq!(asked, sets(snapshot_host_ips()));
        assert_eq!(asked, sets(watch.addresses().unwrap()), "it can be asked again");
        assert!(!watch.changed());
    }

    fn message(kind: u16, flags: u16, body: &[u8]) -> Vec<u8> {
        let mut bytes = ((MESSAGE_HEADER + body.len()) as u32).to_ne_bytes().to_vec();
        bytes.extend(kind.to_ne_bytes());
        bytes.extend(flags.to_ne_bytes());
        bytes.extend([0; 8]);
        bytes.extend(body);
        bytes
    }

    /// Each `(address, prefix)` as the kernel tells of it, and what a guest may then not reach.
    fn told_of(addresses: &[(&str, u8)], host_loopback: bool) -> EgressPolicy {
        let mut list = AddressList::default();
        for (ip, prefix) in addresses {
            let mut body = vec![libc::AF_INET6 as u8, *prefix, 0, 0, 1, 0, 0, 0];
            body.extend(20u16.to_ne_bytes());
            body.extend(libc::IFA_ADDRESS.to_ne_bytes());
            body.extend(ip.parse::<Ipv6Addr>().unwrap().octets());
            list.take(&message(libc::RTM_NEWADDR, 0, &body)).unwrap();
        }
        EgressPolicy::from_snapshot(host_loopback, list.found, false)
    }

    #[test]
    fn a_guest_does_not_reach_the_host_as_the_router_of_its_subnets() {
        let addresses = [("2a02:8109:1:2::17", 64), ("fd42:1:2:3::5", 56), ("2a02:8109:9::1", 127)];
        let policy = told_of(&addresses, false);
        let blocked = |ip: &str| policy.is_blocked_v6_cached(ip.parse().unwrap());
        for ip in ["2a02:8109:1:2::17", "2a02:8109:1:2::", "fd42:1:2::", "2a02:8109:9::1"] {
            assert!(blocked(ip), "{ip}");
        }
        for ip in ["2a02:8109:1:2::1", "2a02:8109:1:3::", "fd42:1:2:3::", "2a02:8109:9::"] {
            assert!(!blocked(ip), "{ip}");
        }
        let let_to_the_host = told_of(&addresses, true);
        assert!(!let_to_the_host.is_blocked_v6_cached("2a02:8109:1:2::".parse().unwrap()));
    }

    /// The kernel lists the ones it takes, which is none unless this PC forwards IPv6.
    #[test]
    fn every_anycast_address_the_kernel_takes_is_known() {
        let table = std::fs::read_to_string("/proc/self/net/anycast6").unwrap_or_default();
        let known = AddressWatch::open().unwrap().addresses().unwrap().anycast_v6;
        for line in table.lines() {
            let address = line.split_whitespace().nth(2).unwrap();
            let address = Ipv6Addr::from(u128::from_str_radix(address, 16).unwrap());
            assert!(known.contains(&address), "{address} of {known:?}");
        }
    }

    #[test]
    fn a_peer_s_address_is_not_the_host_s_and_a_broken_or_changed_list_is_none() {
        let mut body = vec![libc::AF_INET as u8, 32, 0, 0, 1, 0, 0, 0];
        for (kind, ip) in [(libc::IFA_ADDRESS, [10, 9, 0, 1]), (libc::IFA_LOCAL, [10, 9, 0, 2])] {
            body.extend(8u16.to_ne_bytes());
            body.extend(kind.to_ne_bytes());
            body.extend(ip);
        }
        let address = message(libc::RTM_NEWADDR, 0, &body);
        let mut list = AddressList::default();
        assert!(!list.take(&address).unwrap());
        assert!(list.take(&message(libc::NLMSG_DONE as u16, 0, &[0; 4])).unwrap());
        assert_eq!(list.found.v4, [Ipv4Addr::new(10, 9, 0, 2)]);
        assert!(list.complete && !list.changed_meanwhile && list.found.bcast_v4.is_empty());

        for length in (1..address.len()).filter(|length| *length != MESSAGE_HEADER) {
            assert!(AddressList::default().take(&address[..length]).is_err(), "{length}");
        }
        let error = message(libc::NLMSG_ERROR as u16, 0, &(-libc::EBUSY).to_ne_bytes());
        assert_eq!(AddressList::default().take(&error).unwrap_err().raw_os_error(), Some(libc::EBUSY));
        let mut list = AddressList::default();
        list.take(&message(libc::NLMSG_DONE as u16, libc::NLM_F_DUMP_INTR as u16, &[0; 4])).unwrap();
        assert!(list.changed_meanwhile);
    }
}
