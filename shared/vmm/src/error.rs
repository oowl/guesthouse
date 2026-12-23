// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Platform- and hypervisor-neutral error type for `guesthouse-vmm`.

use std::fmt;
use std::io;

/// Unified error returned by hypervisor backends (HVF, KVM, fake test doubles),
/// interrupt controllers, Stage-2 memory mappers, and vCPU register accessors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmmError {
    /// Generic hypervisor or backend failure.
    Hypervisor(String),
    /// Resource is currently busy.
    Busy,
    /// Invalid argument or unaligned address/size.
    BadArgument(String),
    /// Guest register or execution state is illegal.
    IllegalGuestState,
    /// Out of host or hypervisor resources.
    NoResources,
    /// Required hypervisor device (e.g. GIC / IRQCHIP) is absent.
    NoDevice,
    /// Permission denied (missing hypervisor entitlement or `/dev/kvm` permission).
    Denied,
    /// Object or memory mapping already exists / overlaps an existing slot.
    Exists,
    /// Feature or operation is unsupported on this host or backend.
    Unsupported(String),
    /// Underlying OS `errno` failure.
    Os(i32),
}

impl VmmError {
    #[inline]
    pub fn bad_argument(msg: impl Into<String>) -> Self {
        Self::BadArgument(msg.into())
    }

    #[inline]
    pub fn hypervisor(msg: impl Into<String>) -> Self {
        Self::Hypervisor(msg.into())
    }

    #[inline]
    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self::Unsupported(msg.into())
    }
}

impl fmt::Display for VmmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hypervisor(msg) => write!(f, "hypervisor error: {msg}"),
            Self::Busy => f.write_str("hypervisor resource busy"),
            Self::BadArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::IllegalGuestState => f.write_str("illegal guest CPU state"),
            Self::NoResources => f.write_str("insufficient hypervisor resources"),
            Self::NoDevice => f.write_str("required hypervisor device not present"),
            Self::Denied => f.write_str("hypervisor access denied"),
            Self::Exists => f.write_str("hypervisor object or mapping already exists"),
            Self::Unsupported(msg) => write!(f, "unsupported operation: {msg}"),
            Self::Os(errno) => write!(f, "OS error ({errno}): {}", io::Error::from_raw_os_error(*errno)),
        }
    }
}

impl std::error::Error for VmmError {}

impl From<io::Error> for VmmError {
    fn from(err: io::Error) -> Self {
        if let Some(code) = err.raw_os_error() {
            match code {
                libc::EINVAL => Self::BadArgument(err.to_string()),
                libc::EBUSY => Self::Busy,
                libc::ENOMEM | libc::ENOSPC => Self::NoResources,
                libc::EACCES | libc::EPERM => Self::Denied,
                libc::EEXIST => Self::Exists,
                libc::ENODEV => Self::NoDevice,
                libc::ENOSYS | libc::EOPNOTSUPP => Self::Unsupported(err.to_string()),
                other => Self::Os(other),
            }
        } else {
            Self::Hypervisor(err.to_string())
        }
    }
}

#[cfg(target_os = "macos")]
impl From<guesthouse_hvf_sys::HvError> for VmmError {
    fn from(err: guesthouse_hvf_sys::HvError) -> Self {
        use guesthouse_hvf_sys::HvError;
        match err {
            HvError::Error => Self::Hypervisor(err.to_string()),
            HvError::Busy => Self::Busy,
            HvError::BadArgument => Self::BadArgument(err.to_string()),
            HvError::IllegalGuestState => Self::IllegalGuestState,
            HvError::NoResources => Self::NoResources,
            HvError::NoDevice => Self::NoDevice,
            HvError::Denied => Self::Denied,
            HvError::Exists => Self::Exists,
            HvError::Unsupported => Self::Unsupported(err.to_string()),
            HvError::Unknown(code) => Self::Hypervisor(format!("hv_return_t(0x{:08x})", code as u32)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vmm_error_display_and_io_conversion() {
        let e = VmmError::from(io::Error::from_raw_os_error(libc::EEXIST));
        assert_eq!(e, VmmError::Exists);
        assert!(e.to_string().contains("exists"));

        let e_perm = VmmError::from(io::Error::from_raw_os_error(libc::EACCES));
        assert_eq!(e_perm, VmmError::Denied);

        let e_busy = VmmError::from(io::Error::from_raw_os_error(libc::EBUSY));
        assert_eq!(e_busy, VmmError::Busy);

        let e_other = VmmError::from(io::Error::from_raw_os_error(libc::EIO));
        assert_eq!(e_other, VmmError::Os(libc::EIO));
        assert!(e_other.to_string().contains("OS error"));
    }
}
