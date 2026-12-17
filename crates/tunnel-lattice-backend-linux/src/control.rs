//! Tunnel-specific error translation for Link Lattice's namespace-bound
//! rtnetlink control socket. The wire protocol and link mutations belong to
//! Link; this adapter preserves Tunnel's error contract.
//!
//! A finite control timeout maps to `Platform(Linux(ETIMEDOUT))` and does
//! not prove that a requested mutation was not applied. Observe the device
//! snapshot before retrying an operation whose result is uncertain.

use std::io;

use link_lattice_backend_linux as native;
use tunnel_lattice_core::{Error, Result};

use crate::errno::{self, Class, Op};

pub(crate) use native::{LinkChange, LinkQuery};

#[derive(Debug)]
pub(crate) struct RouteSocket(native::RouteSocket);

impl RouteSocket {
    pub(crate) fn open() -> Result<Self> {
        native::RouteSocket::open().map(Self).map_err(map)
    }

    pub(crate) fn get_link(&mut self, query: LinkQuery<'_>) -> Result<native::Link> {
        self.0.get_link(query).map_err(map)
    }

    pub(crate) fn set_link(&mut self, index: u32, change: LinkChange) -> Result<()> {
        self.0.set_link(index, change).map_err(map)
    }
}

/// A NACK is final. Retain the original errno table and never retry a
/// failed mutation at this layer.
fn map(error: io::Error) -> Error {
    if let Some(code) = error.raw_os_error() {
        return match errno::classify(code, Op::Netlink) {
            Class::Fail(error) => error,
            _ => errno::platform(code),
        };
    }
    match error.kind() {
        io::ErrorKind::InvalidInput => Error::InvalidState,
        io::ErrorKind::Unsupported => Error::Unsupported,
        // Link's rtnetlink control calls have a finite deadline. Preserve a
        // timeout as a retryable native condition rather than disguising it
        // as a malformed kernel reply.
        io::ErrorKind::TimedOut => errno::platform(libc::ETIMEDOUT),
        _ => errno::malformed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_os_control_errors_keep_their_specific_semantics() {
        assert!(map(io::Error::from(io::ErrorKind::InvalidInput)).is_invalid_state());
        assert!(map(io::Error::from(io::ErrorKind::Unsupported)).is_unsupported());
        assert!(matches!(
            map(io::Error::from(io::ErrorKind::TimedOut)),
            Error::Platform(tunnel_lattice_core::PlatformErrorCode::Linux(
                libc::ETIMEDOUT
            ))
        ));
        assert!(matches!(
            map(io::Error::other("decoder failure")),
            Error::Platform(tunnel_lattice_core::PlatformErrorCode::Unknown)
        ));
    }

    #[test]
    fn native_netlink_errors_keep_tunnel_semantics() {
        assert!(map(io::Error::from_raw_os_error(libc::ENODEV)).is_not_found());
        assert!(map(io::Error::from_raw_os_error(libc::EPERM)).is_permission_denied());
        assert!(map(io::Error::from_raw_os_error(libc::EOPNOTSUPP)).is_unsupported());
        assert!(matches!(
            map(io::Error::from_raw_os_error(libc::EINTR)),
            Error::Platform(tunnel_lattice_core::PlatformErrorCode::Linux(libc::EINTR))
        ));
        assert!(matches!(
            map(io::Error::from(io::ErrorKind::TimedOut)),
            Error::Platform(tunnel_lattice_core::PlatformErrorCode::Linux(
                libc::ETIMEDOUT
            ))
        ));
    }
}
