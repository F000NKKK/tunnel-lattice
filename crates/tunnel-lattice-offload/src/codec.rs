//! The pure codec: the virtio-net header, the receive split and the send
//! coalescing (see the parent module for the overview).
//!
//! Nothing here can panic on any input: offsets use checked arithmetic,
//! every slice access goes through `get`, and malformed input becomes a
//! [`DropReason`] (the caller drops the packet and reads again). Nothing
//! allocates, so the receive and send paths stay allocation-free.

use core::cmp::min;
use core::ops::Range;

/// Size of `struct virtio_net_hdr` without the `num_buffers` field, the
/// default (and the only supported) TUN vnet header size.
pub const VNET_HDR_LEN: usize = 10;

/// The largest IP packet (or GSO super-packet) a TUN device exchanges with
/// the kernel: tun sets no `tso_max_size`, so the legacy 64 KiB GSO limit
/// applies.
pub const MAX_PACKET_LEN: usize = 65_536;

/// Size of a receive staging buffer: the header, the largest super-packet
/// and one sentinel byte that only an oversized read can fill.
pub const STAGING_LEN: usize = VNET_HDR_LEN + MAX_PACKET_LEN + 1;

/// The most packets one coalesced write may carry. This is the kernel's
/// `UDP_MAX_SEGMENTS`, which it enforces on a UDP super-packet written to a
/// TUN device; TCP runs use the same bound.
///
/// It does not bound receiving: the split is lazy, so a received
/// super-packet of any segment count costs nothing extra, and dropping one
/// that splits into more segments (TCP with a small MSS) would lose data.
/// A received frame is bounded only by its length checks.
pub const MAX_SEGMENTS: usize = 128;

/// The header of a plain (non-GSO, no checksum offload) packet.
pub const VNET_HDR_NONE: [u8; VNET_HDR_LEN] = [0; VNET_HDR_LEN];

/// `VIRTIO_NET_HDR_GSO_NONE`: not a super-packet.
pub const GSO_NONE: u8 = 0;
/// `VIRTIO_NET_HDR_GSO_TCPV4`: an IPv4 TCP super-packet.
pub const GSO_TCPV4: u8 = 1;
/// `VIRTIO_NET_HDR_GSO_TCPV6`: an IPv6 TCP super-packet.
pub const GSO_TCPV6: u8 = 4;
/// `VIRTIO_NET_HDR_GSO_UDP_L4`: an IPv4 or IPv6 UDP super-packet (USO).
pub const GSO_UDP_L4: u8 = 5;
/// `VIRTIO_NET_HDR_GSO_ECN`: a modifier bit on a TCP `gso_type`.
pub const GSO_ECN: u8 = 0x80;
/// `VIRTIO_NET_HDR_F_NEEDS_CSUM`: the checksum from `csum_start` to the end
/// is partial and must be completed at `csum_start + csum_offset`.
pub const F_NEEDS_CSUM: u8 = 1;
/// `VIRTIO_NET_HDR_F_DATA_VALID`: the checksum was already verified.
/// Accepted by the split without a check of its own.
pub const F_DATA_VALID: u8 = 2;

const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const IPV6_HOP_BY_HOP: u8 = 0;
const IPV6_DEST_OPTS: u8 = 60;
const IPV4_MIN_HDR_LEN: usize = 20;
const IPV6_HDR_LEN: usize = 40;
const TCP_MIN_HDR_LEN: usize = 20;
const UDP_HDR_LEN: usize = 8;
const TCP_CSUM_OFFSET: usize = 16;
const UDP_CSUM_OFFSET: usize = 6;
const TCP_FLAGS_OFFSET: usize = 13;
const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_URG: u8 = 0x20;
const TCP_CWR: u8 = 0x80;
/// IPv4 "more fragments" flag plus the 13-bit fragment offset.
const IPV4_FRAGMENT_MASK: u16 = 0x3fff;
/// The longest IP plus L4 header a coalesced run can carry: an IPv4 header
/// with full options (60) plus a TCP header with full options (60).
const MAX_RUN_HDR_LEN: usize = 120;
const RUN_HEADER_CAP: usize = VNET_HDR_LEN + MAX_RUN_HDR_LEN;

/// Why a received frame was dropped. Every reason means the same thing to
/// the caller (drop the frame, read again); the variants exist so the tests
/// can tell the rejection paths apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// The frame is shorter than the vnet header.
    ShortHeader,
    /// The packet after the header is longer than [`MAX_PACKET_LEN`] (the
    /// read filled the staging sentinel).
    Oversized,
    /// Nothing follows the header.
    EmptyPacket,
    /// `gso_type` (ignoring [`GSO_ECN`]) is not NONE, TCPV4, TCPV6 or UDP_L4.
    UnknownGsoType,
    /// A super-packet without [`F_NEEDS_CSUM`], so `csum_start` does not
    /// locate its L4 header.
    MissingNeedsCsum,
    /// The IP version does not match `gso_type`, or is neither 4 nor 6.
    VersionMismatch,
    /// The IPv4 header length, or the IPv6 header and extension-header
    /// chain, does not fit in the packet.
    BadIpHeader,
    /// The (final) IP protocol is not the one `gso_type` names, or the IPv6
    /// chain holds an extension header other than hop-by-hop or destination
    /// options.
    ProtocolMismatch,
    /// An IPv4 fragment cannot be a super-packet.
    Fragmented,
    /// `csum_start` is not the L4 header offset.
    CsumStartMismatch,
    /// `csum_offset` is not the TCP (16) or UDP (6) checksum offset.
    CsumOffsetMismatch,
    /// The checksum field `csum_start + csum_offset` of a non-GSO packet
    /// does not fit in the packet.
    CsumOutOfRange,
    /// The TCP data offset is below the 20-byte minimum.
    BadL4Header,
    /// The L4 header runs past the end of the packet.
    L4HeaderOutOfRange,
    /// `gso_size` is zero.
    ZeroGsoSize,
    /// A super-packet with headers but no payload.
    EmptyPayload,
    /// A segment's length does not fit its IP or UDP length field.
    SegmentTooLarge,
    /// [`SplitCursor::write_next`] was given a frame other than the one the
    /// cursor validated.
    FrameMismatch,
}

/// The decoded `struct virtio_net_hdr` (native-endian legacy framing).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtioNetHdr {
    /// `VIRTIO_NET_HDR_F_*` bits.
    pub flags: u8,
    /// `VIRTIO_NET_HDR_GSO_*` value, possibly with [`GSO_ECN`].
    pub gso_type: u8,
    /// Advisory header length. The kernel fills it with the skb's linear
    /// length on receive, which can exceed the headers, so the split derives
    /// the real header length itself and ignores this field.
    pub hdr_len: u16,
    /// Payload bytes per segment.
    pub gso_size: u16,
    /// Offset of the L4 header, where checksumming starts.
    pub csum_start: u16,
    /// Offset of the checksum field from `csum_start`.
    pub csum_offset: u16,
}

impl VirtioNetHdr {
    /// Decodes the header from the first [`VNET_HDR_LEN`] bytes of `frame`.
    pub fn decode(frame: &[u8]) -> Result<Self, DropReason> {
        let Some(&[flags, gso_type, h0, h1, s0, s1, c0, c1, o0, o1]) = frame.get(..VNET_HDR_LEN)
        else {
            return Err(DropReason::ShortHeader);
        };
        Ok(Self {
            flags,
            gso_type,
            hdr_len: u16::from_ne_bytes([h0, h1]),
            gso_size: u16::from_ne_bytes([s0, s1]),
            csum_start: u16::from_ne_bytes([c0, c1]),
            csum_offset: u16::from_ne_bytes([o0, o1]),
        })
    }

    /// Encodes the header into its native-endian wire form.
    pub fn encode(&self) -> [u8; VNET_HDR_LEN] {
        let [h0, h1] = self.hdr_len.to_ne_bytes();
        let [s0, s1] = self.gso_size.to_ne_bytes();
        let [c0, c1] = self.csum_start.to_ne_bytes();
        let [o0, o1] = self.csum_offset.to_ne_bytes();
        [self.flags, self.gso_type, h0, h1, s0, s1, c0, c1, o0, o1]
    }
}

// Preserve the existing offload API while sharing the canonical implementation.
pub use ip_lattice_model::checksum::{checksum, fold, sum_words};

/// The IP version of a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ip {
    V4,
    V6,
}

/// The L4 protocol of a super-packet or run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum L4 {
    Tcp,
    Udp,
}

impl L4 {
    fn proto(self) -> u8 {
        match self {
            Self::Tcp => PROTO_TCP,
            Self::Udp => PROTO_UDP,
        }
    }

    fn csum_offset(self) -> usize {
        match self {
            Self::Tcp => TCP_CSUM_OFFSET,
            Self::Udp => UDP_CSUM_OFFSET,
        }
    }
}

fn byte(buf: &[u8], at: usize) -> Option<u8> {
    buf.get(at).copied()
}

fn range(at: usize, len: usize) -> Option<Range<usize>> {
    Some(at..at.checked_add(len)?)
}

fn be16(buf: &[u8], at: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(range(at, 2)?)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

fn be32(buf: &[u8], at: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(range(at, 4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

/// Copies `src` into `dst`; `None` (instead of a panic) on a length
/// mismatch.
fn copy(dst: &mut [u8], src: &[u8]) -> Option<()> {
    if dst.len() != src.len() {
        return None;
    }
    dst.copy_from_slice(src);
    Some(())
}

fn put_byte(buf: &mut [u8], at: usize, value: u8) -> Option<()> {
    *buf.get_mut(at)? = value;
    Some(())
}

fn put_be16(buf: &mut [u8], at: usize, value: u16) -> Option<()> {
    copy(buf.get_mut(range(at, 2)?)?, &value.to_be_bytes())
}

fn put_be32(buf: &mut [u8], at: usize, value: u32) -> Option<()> {
    copy(buf.get_mut(range(at, 4)?)?, &value.to_be_bytes())
}

fn ip_version(pkt: &[u8]) -> Option<Ip> {
    match byte(pkt, 0)? >> 4 {
        4 => Some(Ip::V4),
        6 => Some(Ip::V6),
        _ => None,
    }
}

/// The unfolded pseudo-header sum for an L4 segment of `l4_len` bytes,
/// using the addresses in the fixed IP header of `pkt`.
fn pseudo_sum(pkt: &[u8], ip: Ip, proto: u8, l4_len: usize) -> Option<u64> {
    use ip_lattice_model::{Ipv4Address, Ipv6Address};
    use transport_lattice_model::checksum::{ipv4_seed, ipv6_seed};

    match ip {
        Ip::V4 => {
            let source = Ipv4Address::from(std::net::Ipv4Addr::from(
                <[u8; 4]>::try_from(pkt.get(12..16)?).ok()?,
            ));
            let destination = Ipv4Address::from(std::net::Ipv4Addr::from(
                <[u8; 4]>::try_from(pkt.get(16..20)?).ok()?,
            ));
            Some(ipv4_seed(
                source,
                destination,
                proto,
                u16::try_from(l4_len).ok()?,
            ))
        }
        Ip::V6 => {
            let source = Ipv6Address::from(std::net::Ipv6Addr::from(
                <[u8; 16]>::try_from(pkt.get(8..24)?).ok()?,
            ));
            let destination = Ipv6Address::from(std::net::Ipv6Addr::from(
                <[u8; 16]>::try_from(pkt.get(24..40)?).ok()?,
            ));
            Some(ipv6_seed(
                source,
                destination,
                proto,
                u32::try_from(l4_len).ok()?,
            ))
        }
    }
}

/// Whether a packet of `len` bytes fits its IP length field and, for UDP,
/// its UDP length field.
fn lengths_fit(ip: Ip, l4: L4, l4_off: usize, len: usize) -> bool {
    let fits = |n: Option<usize>| n.is_some_and(|n| u16::try_from(n).is_ok());
    let ip_fits = match ip {
        Ip::V4 => fits(Some(len)),
        Ip::V6 => fits(len.checked_sub(IPV6_HDR_LEN)),
    };
    let l4_fits = match l4 {
        L4::Tcp => true,
        L4::Udp => fits(len.checked_sub(l4_off)),
    };
    len <= MAX_PACKET_LEN && ip_fits && l4_fits
}

/// Validates the IP header of a super-packet carrying `proto` and returns
/// its L4 offset. IPv4 options and IPv6 hop-by-hop / destination-options
/// headers are allowed and copied opaquely into every segment; any other
/// IPv6 extension header (notably routing, which changes the pseudo-header
/// destination) is rejected.
fn l4_offset(pkt: &[u8], ip: Ip, proto: u8) -> Result<usize, DropReason> {
    match ip {
        Ip::V4 => {
            let ihl = usize::from(byte(pkt, 0).ok_or(DropReason::BadIpHeader)? & 0x0f) * 4;
            if ihl < IPV4_MIN_HDR_LEN || ihl > pkt.len() {
                return Err(DropReason::BadIpHeader);
            }
            if byte(pkt, 9) != Some(proto) {
                return Err(DropReason::ProtocolMismatch);
            }
            if be16(pkt, 6).ok_or(DropReason::BadIpHeader)? & IPV4_FRAGMENT_MASK != 0 {
                return Err(DropReason::Fragmented);
            }
            Ok(ihl)
        }
        Ip::V6 => {
            if pkt.len() < IPV6_HDR_LEN {
                return Err(DropReason::BadIpHeader);
            }
            let mut next = byte(pkt, 6).ok_or(DropReason::BadIpHeader)?;
            let mut off = IPV6_HDR_LEN;
            // Each step advances by at least 8 bytes and stops at the end of
            // the packet, so the walk is bounded.
            while next == IPV6_HOP_BY_HOP || next == IPV6_DEST_OPTS {
                let ext_len = off
                    .checked_add(1)
                    .and_then(|at| byte(pkt, at))
                    .and_then(|units| usize::from(units).checked_add(1)?.checked_mul(8))
                    .ok_or(DropReason::BadIpHeader)?;
                next = byte(pkt, off).ok_or(DropReason::BadIpHeader)?;
                off = off
                    .checked_add(ext_len)
                    .filter(|&end| end <= pkt.len())
                    .ok_or(DropReason::BadIpHeader)?;
            }
            if next != proto {
                return Err(DropReason::ProtocolMismatch);
            }
            Ok(off)
        }
    }
}

/// How a validated frame turns into packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    /// Not a super-packet: copy it whole, completing the checksum field at
    /// `csum.1` over `csum.0..` when [`F_NEEDS_CSUM`] was set.
    Whole { csum: Option<(usize, usize)> },
    /// A super-packet: `hdr_len` bytes of IP+L4 headers (the L4 header at
    /// `l4_off`) followed by `payload_len` bytes cut into `gso_size` pieces.
    Gso {
        ip: Ip,
        l4: L4,
        l4_off: usize,
        hdr_len: usize,
        gso_size: usize,
        payload_len: usize,
    },
}

/// What [`SplitCursor::write_next`] produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment {
    /// The next IP packet, this many bytes long, is at the start of the
    /// output buffer.
    Packet(usize),
    /// The output buffer is shorter than the next packet (`needed` bytes).
    /// That packet is dropped and the cursor has moved past it.
    BufferTooSmall {
        /// The length of the dropped packet.
        needed: usize,
    },
    /// Every packet of the frame has been produced.
    Done,
}

/// Lazily splits one received frame (vnet header plus packet) into IP
/// packets, one per [`write_next`](Self::write_next) call.
///
/// The cursor is plain data with no borrow of the frame, so it can live
/// next to the staging buffer it describes; every call takes the frame
/// again and checks it is the one that was validated. It never allocates:
/// each packet is assembled straight into the caller's buffer (headers
/// copied and patched, payload copied once, checksums computed in place).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitCursor {
    plan: Plan,
    frame_len: usize,
    count: usize,
    next: usize,
}

impl SplitCursor {
    /// A cursor with nothing pending, for staging state before the first
    /// read.
    pub const IDLE: Self = Self {
        plan: Plan::Whole { csum: None },
        frame_len: 0,
        count: 0,
        next: 0,
    };

    /// Validates `frame` (the bytes one read returned: vnet header, then
    /// packet) and returns a cursor over the packets it carries.
    ///
    /// A non-GSO frame carries one packet, whose contents are not
    /// inspected beyond the checksum range when [`F_NEEDS_CSUM`] is set. A
    /// TCPv4, TCPv6 or UDP (v4 or v6) super-packet is fully validated
    /// first, so [`write_next`](Self::write_next) cannot fail on it.
    pub fn new(frame: &[u8]) -> Result<Self, DropReason> {
        let hdr = VirtioNetHdr::decode(frame)?;
        let pkt = frame.get(VNET_HDR_LEN..).ok_or(DropReason::ShortHeader)?;
        if pkt.len() > MAX_PACKET_LEN {
            return Err(DropReason::Oversized);
        }
        if pkt.is_empty() {
            return Err(DropReason::EmptyPacket);
        }
        let (plan, count) = match hdr.gso_type & !GSO_ECN {
            GSO_NONE => {
                let csum = if hdr.flags & F_NEEDS_CSUM != 0 {
                    let start = usize::from(hdr.csum_start);
                    let field = start
                        .checked_add(usize::from(hdr.csum_offset))
                        .filter(|&field| field.checked_add(2).is_some_and(|end| end <= pkt.len()))
                        .ok_or(DropReason::CsumOutOfRange)?;
                    Some((start, field))
                } else {
                    None
                };
                (Plan::Whole { csum }, 1)
            }
            GSO_TCPV4 => gso_plan(&hdr, pkt, Some(Ip::V4), L4::Tcp)?,
            GSO_TCPV6 => gso_plan(&hdr, pkt, Some(Ip::V6), L4::Tcp)?,
            GSO_UDP_L4 => gso_plan(&hdr, pkt, None, L4::Udp)?,
            _ => return Err(DropReason::UnknownGsoType),
        };
        Ok(Self {
            plan,
            frame_len: frame.len(),
            count,
            next: 0,
        })
    }

    /// How many packets the frame carries in total.
    pub fn segments(&self) -> usize {
        self.count
    }

    /// How many packets have not been produced (or dropped) yet.
    pub fn remaining(&self) -> usize {
        self.count.saturating_sub(self.next)
    }

    /// Whether every packet has been produced (or dropped).
    pub fn is_finished(&self) -> bool {
        self.remaining() == 0
    }

    /// The length of the next packet, without producing or dropping it, so
    /// a caller can check it fits before [`write_next`](Self::write_next)
    /// consumes it. `None` when every packet has been produced, or when the
    /// cursor's plan cannot size it (the next `write_next` then ends the
    /// cursor with [`DropReason::FrameMismatch`]).
    pub fn next_len(&self) -> Option<usize> {
        if self.is_finished() {
            return None;
        }
        self.segment_len(self.next)
    }

    /// Writes the next packet of `frame` to the start of `out` and advances.
    ///
    /// `frame` must be the frame passed to [`new`](Self::new); a frame of a
    /// different length ends the cursor with
    /// [`DropReason::FrameMismatch`]. A too-short `out` drops only the
    /// current packet ([`Segment::BufferTooSmall`]).
    pub fn write_next(&mut self, frame: &[u8], out: &mut [u8]) -> Result<Segment, DropReason> {
        if self.is_finished() {
            return Ok(Segment::Done);
        }
        let k = self.next;
        self.next = k.saturating_add(1);
        if frame.len() != self.frame_len {
            self.next = self.count;
            return Err(DropReason::FrameMismatch);
        }
        let last = self.next == self.count;
        let Some(len) = self.segment_len(k) else {
            self.next = self.count;
            return Err(DropReason::FrameMismatch);
        };
        let Some(dst) = out.get_mut(..len) else {
            return Ok(Segment::BufferTooSmall { needed: len });
        };
        let written = frame
            .get(VNET_HDR_LEN..)
            .and_then(|pkt| write_segment(self.plan, pkt, dst, k, last));
        match written {
            Some(()) => Ok(Segment::Packet(len)),
            None => {
                self.next = self.count;
                Err(DropReason::FrameMismatch)
            }
        }
    }

    fn segment_len(&self, k: usize) -> Option<usize> {
        match self.plan {
            Plan::Whole { .. } => self.frame_len.checked_sub(VNET_HDR_LEN),
            Plan::Gso {
                hdr_len,
                gso_size,
                payload_len,
                ..
            } => {
                let left = payload_len.checked_sub(k.checked_mul(gso_size)?)?;
                hdr_len.checked_add(min(gso_size, left))
            }
        }
    }
}

/// Validates a super-packet `pkt` against its header. `want` is the IP
/// version `gso_type` implies (`None` for UDP_L4, which allows both).
fn gso_plan(
    hdr: &VirtioNetHdr,
    pkt: &[u8],
    want: Option<Ip>,
    l4: L4,
) -> Result<(Plan, usize), DropReason> {
    if hdr.flags & F_NEEDS_CSUM == 0 {
        return Err(DropReason::MissingNeedsCsum);
    }
    let ip = ip_version(pkt).ok_or(DropReason::VersionMismatch)?;
    if want.is_some_and(|want| want != ip) {
        return Err(DropReason::VersionMismatch);
    }
    let l4_off = l4_offset(pkt, ip, l4.proto())?;
    if usize::from(hdr.csum_start) != l4_off {
        return Err(DropReason::CsumStartMismatch);
    }
    if usize::from(hdr.csum_offset) != l4.csum_offset() {
        return Err(DropReason::CsumOffsetMismatch);
    }
    let l4_hdr_len = match l4 {
        L4::Tcp => {
            let data_offset = l4_off
                .checked_add(12)
                .and_then(|at| byte(pkt, at))
                .ok_or(DropReason::L4HeaderOutOfRange)?;
            let len = usize::from(data_offset >> 4) * 4;
            if len < TCP_MIN_HDR_LEN {
                return Err(DropReason::BadL4Header);
            }
            len
        }
        L4::Udp => UDP_HDR_LEN,
    };
    let hdr_len = l4_off
        .checked_add(l4_hdr_len)
        .filter(|&len| len <= pkt.len())
        .ok_or(DropReason::L4HeaderOutOfRange)?;
    let gso_size = usize::from(hdr.gso_size);
    if gso_size == 0 {
        return Err(DropReason::ZeroGsoSize);
    }
    let payload_len = pkt.len().saturating_sub(hdr_len);
    if payload_len == 0 {
        return Err(DropReason::EmptyPayload);
    }
    // No segment-count cap: the payload is at most 64 KiB, so even one-byte
    // segments stay countable, and every per-segment field (IPv4 id, TCP
    // sequence) is computed with wrapping or checked arithmetic.
    let count = payload_len.div_ceil(gso_size);
    let largest = hdr_len.saturating_add(min(gso_size, payload_len));
    if !lengths_fit(ip, l4, l4_off, largest) {
        return Err(DropReason::SegmentTooLarge);
    }
    let plan = Plan::Gso {
        ip,
        l4,
        l4_off,
        hdr_len,
        gso_size,
        payload_len,
    };
    Ok((plan, count))
}

/// Assembles packet `k` of `pkt` into `dst`, which is exactly that packet's
/// length. `None` only if `pkt` is not the validated packet.
fn write_segment(plan: Plan, pkt: &[u8], dst: &mut [u8], k: usize, last: bool) -> Option<()> {
    let (ip, l4, l4_off, hdr_len, gso_size) = match plan {
        Plan::Whole { csum } => {
            copy(dst, pkt)?;
            if let Some((start, field)) = csum {
                // Virtio semantics: the field already holds the partial
                // pseudo-header sum; checksum from `start` to the end. A
                // zero result is sent as 0xffff, as the kernel does, since
                // a zero UDP checksum means "none".
                let sum = checksum(dst.get(start..)?, 0);
                put_be16(dst, field, if sum == 0 { 0xffff } else { sum })?;
            }
            return Some(());
        }
        Plan::Gso {
            ip,
            l4,
            l4_off,
            hdr_len,
            gso_size,
            ..
        } => (ip, l4, l4_off, hdr_len, gso_size),
    };
    let seg_len = dst.len();
    let payload_off = k.checked_mul(gso_size)?;
    let src = hdr_len.checked_add(payload_off)?;
    let payload_len = seg_len.checked_sub(hdr_len)?;
    copy(dst.get_mut(..hdr_len)?, pkt.get(..hdr_len)?)?;
    copy(dst.get_mut(hdr_len..)?, pkt.get(range(src, payload_len)?)?)?;

    match ip {
        Ip::V4 => {
            put_be16(dst, 2, u16::try_from(seg_len).ok()?)?;
            // The id is modulo 2^16, like the kernel's per-segment increment.
            let id = be16(pkt, 4)?.wrapping_add(u16::try_from(k & 0xffff).ok()?);
            put_be16(dst, 4, id)?;
            put_be16(dst, 10, 0)?;
            let sum = checksum(dst.get(..l4_off)?, 0);
            put_be16(dst, 10, sum)?;
        }
        Ip::V6 => put_be16(
            dst,
            4,
            u16::try_from(seg_len.checked_sub(IPV6_HDR_LEN)?).ok()?,
        )?,
    }

    let l4_len = seg_len.checked_sub(l4_off)?;
    match l4 {
        L4::Tcp => {
            // Sequence numbers are modulo 2^32.
            let seq =
                be32(pkt, l4_off.checked_add(4)?)?.wrapping_add(u32::try_from(payload_off).ok()?);
            put_be32(dst, l4_off.checked_add(4)?, seq)?;
            // As the kernel's TCP segmentation: FIN and PSH only on the last
            // segment, CWR only on the first.
            let flags_at = l4_off.checked_add(TCP_FLAGS_OFFSET)?;
            let mut flags = byte(pkt, flags_at)?;
            if !last {
                flags &= !(TCP_FIN | TCP_PSH);
            }
            if k > 0 {
                flags &= !TCP_CWR;
            }
            put_byte(dst, flags_at, flags)?;
        }
        L4::Udp => put_be16(dst, l4_off.checked_add(4)?, u16::try_from(l4_len).ok()?)?,
    }
    use ip_lattice_model::{Ipv4Address, Ipv6Address};
    let updated = match ip {
        Ip::V4 => {
            let source = Ipv4Address::from(std::net::Ipv4Addr::from(
                <[u8; 4]>::try_from(dst.get(12..16)?).ok()?,
            ));
            let destination = Ipv4Address::from(std::net::Ipv4Addr::from(
                <[u8; 4]>::try_from(dst.get(16..20)?).ok()?,
            ));
            let bytes = dst.get_mut(l4_off..)?;
            match l4 {
                L4::Tcp => transport_lattice_tcp::update_checksum_ipv4(bytes, source, destination),
                L4::Udp => transport_lattice_udp::update_checksum_ipv4(bytes, source, destination),
            }
        }
        Ip::V6 => {
            let source = Ipv6Address::from(std::net::Ipv6Addr::from(
                <[u8; 16]>::try_from(dst.get(8..24)?).ok()?,
            ));
            let destination = Ipv6Address::from(std::net::Ipv6Addr::from(
                <[u8; 16]>::try_from(dst.get(24..40)?).ok()?,
            ));
            let bytes = dst.get_mut(l4_off..)?;
            match l4 {
                L4::Tcp => transport_lattice_tcp::update_checksum_ipv6(bytes, source, destination),
                L4::Udp => transport_lattice_udp::update_checksum_ipv6(bytes, source, destination),
            }
        }
    };
    updated.then_some(())
}

mod coalesce;
pub use coalesce::{Run, plan_run};

#[cfg(test)]
mod tests;
