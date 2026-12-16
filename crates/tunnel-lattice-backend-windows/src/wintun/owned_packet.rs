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

    /// Sends one packet composed of immutable ranges, in their given order.
    ///
    /// The total length is checked before reserving one native TX slot.
    /// Each range is copied directly into that slot, without flattening
    /// into a temporary packet. This is not a batch of separate packets.
    /// Cancellation while waiting for capacity reserves no native slot;
    /// after reservation the entire packet is written and committed without
    /// suspending. Wintun RX and TX are distinct rings.
    pub async fn send_packet_parts(&self, parts: &[&[u8]]) -> tunnel_lattice_core::Result<usize> {
        self.shared.send_parts(parts).await
    }
}

impl tunnel_lattice_platform::AsyncPacketSource for WindowsDevice {
    type Packet = WindowsPacket;

    async fn recv_packet(&self) -> tunnel_lattice_core::Result<Self::Packet> {
        WindowsDevice::recv_packet(self).await
    }
}

impl<B: AsRef<[u8]> + Send> tunnel_lattice_platform::AsyncPacketSink<B> for WindowsDevice {
    async fn send_packet(&self, packet: B) -> (B, tunnel_lattice_core::Result<usize>) {
        let result = self.shared.send(packet.as_ref()).await;
        (packet, result)
    }
}

impl tunnel_lattice_platform::AsyncPacketPartsSink for WindowsDevice {
    async fn send_parts(
        &self,
        packet: tunnel_lattice_platform::PacketParts<'_>,
    ) -> tunnel_lattice_core::Result<usize> {
        // The ring still enforces its own packet-size limit before reservation.
        self.shared.send_parts(packet.as_slices()).await
    }
}
