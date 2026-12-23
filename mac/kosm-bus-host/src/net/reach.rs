// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! How far the traffic a guest starts may go. The host's own forwards into the guest work the same in
//! every case, as they never leave the host's loopback.

use std::io;
use std::net::IpAddr;
use std::os::fd::RawFd;

/// How far the traffic a guest starts may go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    /// Anywhere the egress policy allows, by whatever route the host has.
    #[default]
    Anywhere,
    /// Nowhere. The guest gets an address and no gateway, name server or IPv6, as from QEMU's user
    /// network with `restrict=on`, and only answers what the host's forwards bring it.
    HostOnly,
    /// Out through one of the host's interfaces, a VPN's for one, and by no other way.
    OnlyThrough(OnlyThrough),
}

/// A guest's one way out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlyThrough {
    pub interface: OutboundInterface,
    /// Whether the interface leads anywhere over IPv6. Without it the guest gets no IPv6 at all.
    pub ipv6: bool,
    /// The name server the guest's names are asked of, through the interface like everything else.
    /// The host's own resolver would ask by whatever route the host has.
    pub dns: IpAddr,
}

impl Reach {
    /// The interface every socket opened for the guest has to be bound to, if there is one.
    #[inline]
    pub(super) fn interface(&self) -> Option<&OutboundInterface> {
        match self {
            Self::OnlyThrough(only) => Some(&only.interface),
            Self::Anywhere | Self::HostOnly => None,
        }
    }

    /// Whether the guest is told of a gateway and a name server.
    #[inline]
    pub(super) fn has_gateway(&self) -> bool {
        *self != Self::HostOnly
    }

    /// Whether the guest gets IPv6, which no forward needs.
    #[inline]
    pub(super) fn has_ipv6(&self) -> bool {
        match self {
            Self::Anywhere => true,
            Self::HostOnly => false,
            Self::OnlyThrough(only) => only.ipv6,
        }
    }
}

/// One of the host's network interfaces, by the number it had when it was looked up.
///
/// The kernel gives each interface a number of its own and hands none out again, so a socket bound
/// to the number is bound to this very interface. Once that has gone, the kernel has no route for
/// the socket, and an interface that comes back under the same name is another one: nothing gets
/// out until the machine is started again, just as with passt on the QEMU backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundInterface {
    name: String,
    index: libc::c_int,
}

impl OutboundInterface {
    #[inline]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Looks the interface up and tries binding a socket to it, so a kernel that wouldn't let an
    /// unprivileged process do that (before Linux 5.7) stops the start and not each connection.
    #[cfg(target_os = "linux")]
    pub fn find(name: &str) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let c_name = std::ffi::CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interface name has a NUL"))?;
        // SAFETY: `c_name` is NUL-terminated and only read.
        let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
        let index = libc::c_int::try_from(index).unwrap_or(0);
        if index == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{name} is not there, so nothing may use the network"),
            ));
        }
        let found = Self { name: name.to_owned(), index };
        // SAFETY: `socket` takes only scalar arguments.
        let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` was just returned by `socket`.
        let probe = unsafe { OwnedFd::from_raw_fd(raw) };
        found
            .bind(probe.as_raw_fd())
            .map_err(|err| io::Error::new(err.kind(), format!("a socket can't be kept to {name}: {err}")))?;
        Ok(found)
    }

    /// Only Linux can hold a guest to an interface.
    #[cfg(not(target_os = "linux"))]
    pub fn find(name: &str) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("a guest can't be held to {name} on this host"),
        ))
    }

    /// Binds a socket to the interface. A socket this fails for must not be used.
    #[cfg(target_os = "linux")]
    pub(super) fn bind(&self, fd: RawFd) -> io::Result<()> {
        // SAFETY: `self.index` is a readable `c_int` for the length given.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_BINDTOIFINDEX,
                (&raw const self.index).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn bind(&self, _fd: RawFd) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn an_interface_that_is_not_there_is_refused() {
        let err = OutboundInterface::find("no-such0").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("no-such0 is not there"), "{err}");
        assert!(OutboundInterface::find("lo\0x").is_err());
        assert!(OutboundInterface::find("").is_err());
    }

    #[test]
    fn each_reach_says_what_the_guest_gets() {
        let lo = OutboundInterface::find("lo").unwrap();
        assert_eq!(lo.name(), "lo");
        let held = |ipv6| {
            Reach::OnlyThrough(OnlyThrough { interface: lo.clone(), ipv6, dns: IpAddr::from([10, 64, 0, 1]) })
        };
        assert_eq!(Reach::default(), Reach::Anywhere);
        for (reach, gateway, ipv6, interface) in [
            (Reach::Anywhere, true, true, None),
            (Reach::HostOnly, false, false, None),
            (held(true), true, true, Some(&lo)),
            (held(false), true, false, Some(&lo)),
        ] {
            assert_eq!(reach.has_gateway(), gateway, "{reach:?}");
            assert_eq!(reach.has_ipv6(), ipv6, "{reach:?}");
            assert_eq!(reach.interface(), interface, "{reach:?}");
        }
    }
}
