//! Borrowed scatter/gather transmission of a single native packet.

use std::future::Future;

use tunnel_lattice_core::{Error, Result};

/// Maximum nonempty ranges in one portable packet-parts request.
///
/// This bounds native stack descriptor storage independently of OS limits.
/// Empty ranges do not occupy descriptors.
pub const MAX_PACKET_PARTS: usize = 64;

/// Validated, borrowed ranges forming exactly one packet in order.
///
/// Construction checks the range count and total byte length without
/// allocating or copying payload. Device-specific size limits still apply.
#[derive(Clone, Copy, Debug)]
pub struct PacketParts<'a> {
    slices: &'a [&'a [u8]],
    byte_len: usize,
    part_count: usize,
}

impl<'a> PacketParts<'a> {
    /// Rejects empty packets, more than `MAX_PACKET_PARTS` nonempty ranges,
    /// or lengths that cannot fit a signed native byte count.
    pub fn new(slices: &'a [&'a [u8]]) -> Result<Self> {
        let mut byte_len = 0usize;
        let mut part_count = 0;
        for slice in slices.iter().filter(|slice| !slice.is_empty()) {
            part_count += 1;
            if part_count > MAX_PACKET_PARTS {
                return Err(Error::TooManyPacketParts {
                    limit: MAX_PACKET_PARTS,
                });
            }
            byte_len = byte_len
                .checked_add(slice.len())
                .ok_or(Error::PacketLengthOverflow)?;
        }
        if byte_len == 0 {
            return Err(Error::EmptyPacket);
        }
        if byte_len > isize::MAX as usize {
            return Err(Error::PacketLengthOverflow);
        }
        Ok(Self {
            slices,
            byte_len,
            part_count,
        })
    }

    /// Total payload bytes (excluding any provider framing).
    pub const fn byte_len(&self) -> usize {
        self.byte_len
    }

    /// Number of nonempty payload ranges.
    pub const fn part_count(&self) -> usize {
        self.part_count
    }

    /// Original borrowed slice list, including any empty ranges.
    pub const fn as_slices(&self) -> &'a [&'a [u8]] {
        self.slices
    }

    /// Original nonempty ranges, in their supplied order.
    pub fn iter(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.slices
            .iter()
            .copied()
            .filter(|slice| !slice.is_empty())
    }
}

/// Explicit native scatter/gather sending: one packet, not a packet batch.
///
/// The provider reads the supplied ranges directly, with no intermediating
/// payload assembly, heap fallback or worker. Native transfers may copy
/// into kernel storage or a mandatory device ring. Providers may reject
/// unsupported device kinds or sizes. On success the complete packet was
/// accepted and the result equals `packet.byte_len()`; a partial write
/// is an error, never a request to send a remainder as another packet.
///
/// Dropping a pending future ends all native accesses to these borrowed
/// ranges. Delivery after cancellation is unknown, but an entire packet
/// may have been accepted at most once.
pub trait AsyncPacketPartsSink: Sync {
    /// Sends the ranges in order as one device packet.
    fn send_parts(&self, packet: PacketParts<'_>) -> impl Future<Output = Result<usize>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_count_and_nonempty_total() {
        assert!(matches!(PacketParts::new(&[]), Err(Error::EmptyPacket)));
        assert!(matches!(
            PacketParts::new(&[b"", b""]),
            Err(Error::EmptyPacket)
        ));
        let maximum = [b"x".as_slice(); MAX_PACKET_PARTS];
        let packet = PacketParts::new(&maximum).unwrap();
        assert_eq!(packet.part_count(), MAX_PACKET_PARTS);
        assert_eq!(packet.byte_len(), MAX_PACKET_PARTS);
        let excess = [b"x".as_slice(); MAX_PACKET_PARTS + 1];
        assert!(matches!(
            PacketParts::new(&excess),
            Err(Error::TooManyPacketParts {
                limit: MAX_PACKET_PARTS
            })
        ));
    }

    #[test]
    fn ranges_keep_order_and_original_addresses() {
        let a = [1, 2, 3];
        let b = [4, 5];
        let slices: [&[u8]; 4] = [&[], &a[1..], &[], &b];
        let packet = PacketParts::new(&slices).unwrap();
        assert_eq!(packet.byte_len(), 4);
        assert_eq!(packet.part_count(), 2);
        let mut ranges = packet.iter();
        assert_eq!(ranges.next().unwrap().as_ptr(), a[1..].as_ptr());
        assert_eq!(ranges.next().unwrap().as_ptr(), b.as_ptr());
        assert!(ranges.next().is_none());
    }
}
