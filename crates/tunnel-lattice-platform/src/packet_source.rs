//! Native or caller-selected packet ownership independent of an executor.

use std::future::Future;

use tunnel_lattice_core::Result;

/// Receives one complete packet as its original storage owner.
///
/// The concrete associated type may own a driver ring slot, a pool lease,
/// or another initialized memory region. Implementations must not flatten
/// or copy a packet merely to satisfy this trait. Consumers parse borrowed
/// bytes and move the returned owner; dropping it releases its storage.
/// No assumption is made that the owner supports mutable access or Clone.
/// Device framing is the same as `AsyncPacketIo::recv`.
pub trait AsyncPacketSource: Sync {
    /// Concrete independently movable owner of the valid packet bytes.
    type Packet: AsRef<[u8]> + Send;

    /// Receives one packet. The future owns any pending storage reservation.
    ///
    /// Cancellation must not invalidate live bytes or leak storage. A
    /// backend with outstanding native I/O must retain its owner until
    /// completion, even if the caller drops the future. If no storage is
    /// available, return the documented exhaustion error without reading
    /// a packet, or wait for capacity using the provider's explicit policy.
    /// No implicit heap fallback is permitted.
    fn recv_packet(&self) -> impl Future<Output = Result<Self::Packet>> + Send;
}
