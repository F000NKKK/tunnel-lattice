//! Ownership-preserving native packet transmission.

use std::future::Future;

use tunnel_lattice_core::Result;

/// Transmits one complete packet while retaining its concrete storage owner.
///
/// This is a separate, explicit provider contract: a borrowed
/// [`crate::AsyncPacketIo`] implementation alone does not establish that
/// pending native I/O can be performed without a staging copy. Providers
/// implement this trait for the owner types they support. No heap fallback,
/// worker, owner cloning, or intermediate payload assembly is implied.
///
/// The owner exposes the complete packet (an IP packet for TUN or Ethernet
/// frame for TAP). OS/device transfers may require copies, such as a separate
/// Wintun transmit ring; those copies are not ownership transfers.
pub trait AsyncPacketSink<B>: Sync
where
    B: AsRef<[u8]> + Send,
{
    /// Moves a packet into the operation and returns the same owner on
    /// completion, on both success and failure. Its allocation and visible
    /// byte range must be preserved; `Ok(n)` reports the number of bytes
    /// sent as in [`crate::AsyncPacketIo::send`].
    ///
    /// # Cancellation
    ///
    /// If the future is dropped, the owner is released only after every
    /// native access to its bytes has ended. A pending completion backend
    /// must keep the original owner until then (and may restrict `B` to
    /// independently living storage). A readiness-only backend can release
    /// it on drop because native access ends before returning `Pending`.
    /// As with borrowed send, delivery after cancellation is unknown:
    /// the whole packet may have been sent at most once or not at all.
    fn send_packet(&self, packet: B) -> impl Future<Output = (B, Result<usize>)> + Send;
}
