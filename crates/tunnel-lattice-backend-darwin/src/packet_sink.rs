//! Native readiness-based owner transmission for both utun and BPF.

use tunnel_lattice_core::Result;
use tunnel_lattice_platform::{AsyncPacketIo, AsyncPacketSink};

use crate::DarwinDevice;

impl<B: AsRef<[u8]> + Send> AsyncPacketSink<B> for DarwinDevice {
    async fn send_packet(&self, packet: B) -> (B, Result<usize>) {
        let result = AsyncPacketIo::send(self, packet.as_ref()).await;
        (packet, result)
    }
}
