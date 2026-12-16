//! Ownership-preserving framing over a native scatter/gather sink.

use async_lattice::io::validate_message_count;
use tunnel_lattice_core::{Error, Result};
use tunnel_lattice_platform::{AsyncPacketPartsSink, PacketParts};

/// Sends a header, an owned packet's visible bytes and a trailer as one packet.
///
/// Only a native scatter/gather sink can drive this adapter. It constructs
/// descriptors on the stack, borrows the owner directly and neither allocates
/// nor copies payload at this layer. Native device transfers may still copy
/// bytes (for example into Wintun's mandatory transmit ring).
///
/// Empty ranges are skipped; an all-empty packet is rejected before touching
/// the sink. On successful send or any error (including invalid input), the
/// returned owner is the original value and the byte count includes framing.
/// A provider reporting a successful byte count different from the complete
/// packet length is rejected with `Error::InvalidSendCount` without retrying.
/// The caller is responsible for a valid complete device packet; this
/// function does not calculate protocol headers or checksums.
///
/// # Cancellation
///
/// The native send borrows the ranges from the original owner. Dropping the
/// outer future ends the native borrow before releasing the owner, so a pool
/// slot cannot be recycled while native I/O accesses it. Like other native
/// sends, cancellation does not guarantee whether the packet was accepted.
pub async fn send_framed_packet<D, B>(
    sink: &D,
    header: &[u8],
    packet: B,
    trailer: &[u8],
) -> (B, Result<usize>)
where
    D: AsyncPacketPartsSink + ?Sized,
    B: AsRef<[u8]> + Send,
{
    let ranges = [header, packet.as_ref(), trailer];
    let result = match PacketParts::new(&ranges) {
        Ok(parts) => match sink.send_parts(parts).await {
            Ok(written) => validate_message_count(parts.byte_len(), written).map_err(|error| {
                Error::InvalidSendCount {
                    expected: error.expected,
                    actual: error.actual,
                }
            }),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    (packet, result)
}

#[cfg(test)]
mod tests;
