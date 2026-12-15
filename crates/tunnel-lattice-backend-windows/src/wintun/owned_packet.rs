//! Native ring-slot ownership exposed without a staging allocation.

use super::{Api, WindowsDevice};
use crate::packet::OwnedReceived;

/// A move-only IPv4 or IPv6 packet in Wintun's receive ring.
///
/// Borrow the original bytes with `AsRef<[u8]>`. The slot stays live until
/// this value is dropped, including if the device handle was dropped first.
/// Do not hold packets indefinitely: retained slots consume ring capacity.
/// No payload copy or per-packet heap allocation is performed.
pub struct WindowsPacket(OwnedReceived<Api>);

// SAFETY: Wintun documents receive and release as thread-safe. The slot is
// immutable while borrowed and the shared session cannot end before release.
unsafe impl Send for WindowsPacket {}
unsafe impl Sync for WindowsPacket {}

impl AsRef<[u8]> for WindowsPacket {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl WindowsDevice {
    /// Receives a packet by transferring ownership of the driver's ring slot.
    ///
    /// Cancellation while waiting leaves the packet queued. No suspension
    /// occurs after a slot is obtained. A request to bring the device Down
    /// returns InvalidState while any such packet is live; release the packet
    /// and retry. This path does not copy into a caller-provided slab.
    pub async fn recv_packet(&self) -> tunnel_lattice_core::Result<WindowsPacket> {
        self.shared
            .recv_with(|session| session.try_receive_owned().map(WindowsPacket))
            .await
    }
}
