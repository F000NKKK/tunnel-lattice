//! Coalescing packet runs into virtio-net super-packets.

use super::*;
use ip_lattice_ipv4::Ipv4PacketRef;
use ip_lattice_ipv6::Ipv6PacketRef;
use transport_lattice_tcp::TcpSegmentRef;
use transport_lattice_udp::UdpDatagramRef;

/// Header facts of one packet that may join a coalesced run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Flow {
    ip: Ip,
    l4: L4,
    l4_off: usize,
    hdr_len: usize,
    payload_len: usize,
    tcp_flags: u8,
}

/// Classifies `pkt` as a coalescing candidate: a well-formed, unfragmented
/// IPv4 (any options) or IPv6 (no extension headers) TCP or UDP packet
/// with a non-empty payload, consistent length fields and valid IP and L4
/// checksums, and for TCP no SYN, FIN, RST, URG or CWR. Checking the
/// checksums keeps coalescing from turning a corrupt packet into segments
/// with freshly computed, valid checksums.
fn coalescible(pkt: &[u8]) -> Option<Flow> {
    if pkt.len() > MAX_PACKET_LEN {
        return None;
    }
    let ip = ip_version(pkt)?;
    let (l4_off, proto, transport) = match ip {
        Ip::V4 => {
            let packet = Ipv4PacketRef::parse(pkt).ok()?;
            if packet.bytes().len() != pkt.len()
                || packet.is_fragmented()
                || checksum(packet.header(), 0) != 0
            {
                return None;
            }
            (packet.header().len(), packet.protocol(), packet.payload())
        }
        Ip::V6 => {
            let packet = Ipv6PacketRef::parse(pkt).ok()?;
            if packet.bytes().len() != pkt.len() {
                return None;
            }
            // Offload deliberately does not coalesce extension headers.
            (IPV6_HDR_LEN, packet.next_header(), packet.payload())
        }
    };
    let (l4, l4_hdr_len, tcp_flags) = match proto {
        PROTO_TCP => {
            let segment = TcpSegmentRef::parse(transport).ok()?;
            let flags = segment.flags();
            if flags & (TCP_FIN | TCP_SYN | TCP_RST | TCP_URG | TCP_CWR) != 0 {
                return None;
            }
            (L4::Tcp, transport.len() - segment.payload().len(), flags)
        }
        PROTO_UDP => {
            let datagram = UdpDatagramRef::parse(transport).ok()?;
            // A zero UDP checksum means "none"; it cannot be validated.
            if datagram.bytes().len() != transport.len() || datagram.checksum() == 0 {
                return None;
            }
            (L4::Udp, UDP_HDR_LEN, 0)
        }
        _ => return None,
    };
    let hdr_len = l4_off.checked_add(l4_hdr_len)?;
    let payload_len = pkt.len().checked_sub(hdr_len)?;
    let l4_len = pkt.len().checked_sub(l4_off)?;
    let pseudo = pseudo_sum(pkt, ip, proto, l4_len)?;
    if payload_len == 0 || checksum(pkt.get(l4_off..)?, pseudo) != 0 {
        return None;
    }
    Some(Flow {
        ip,
        l4,
        l4_off,
        hdr_len,
        payload_len,
        tcp_flags,
    })
}

/// Cheap shape checks before parsing and checksumming a subsequent packet.
/// A match does not establish validity: `coalescible` must still check
/// fragmentation, length fields and both checksums before joining the run.
fn candidate_shape_matches(pkt: &[u8], flow: &Flow, gso_size: usize) -> bool {
    if pkt.len() > MAX_PACKET_LEN || ip_version(pkt) != Some(flow.ip) {
        return false;
    }
    let Some(max_len) = flow.hdr_len.checked_add(gso_size) else {
        return false;
    };
    if pkt.len() <= flow.hdr_len || pkt.len() > max_len {
        return false;
    }
    let Some(proto) = pkt.get(match flow.ip {
        Ip::V4 => 9,
        Ip::V6 => 6,
    }) else {
        return false;
    };
    *proto == flow.l4.proto()
}

/// Whether `a` and `b` are equal over `r` (and both long enough).
fn same(a: &[u8], b: &[u8], r: Range<usize>) -> bool {
    match (a.get(r.clone()), b.get(r)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Whether `pkt` continues the run that starts at `first` and currently
/// ends at `prev`: headers identical to `first` except the fields the
/// kernel's split rewrites, the IPv4 id one past `prev`'s, and for TCP the
/// sequence number right after `prev`'s payload.
fn continues(first: &[u8], prev: &[u8], prev_flow: &Flow, pkt: &[u8], flow: &Flow) -> bool {
    let l4 = flow.l4_off;
    let ip_ok = match flow.ip {
        // Version/IHL and TOS; flags/fragment, TTL and protocol; addresses
        // and options. Not: total length, id, header checksum.
        Ip::V4 => {
            same(first, pkt, 0..2)
                && same(first, pkt, 6..10)
                && same(first, pkt, 12..l4)
                && be16(pkt, 4)
                    .is_some_and(|id| Some(id) == be16(prev, 4).map(|p| p.wrapping_add(1)))
        }
        // Version/class/flow label; next header, hop limit and addresses.
        // Not: payload length.
        Ip::V6 => same(first, pkt, 0..4) && same(first, pkt, 6..IPV6_HDR_LEN),
    };
    if !ip_ok {
        return false;
    }
    match flow.l4 {
        L4::Tcp => {
            let at = |off: usize| l4.saturating_add(off);
            let flags_match = byte(first, at(TCP_FLAGS_OFFSET)).map(|f| f & !TCP_PSH)
                == byte(pkt, at(TCP_FLAGS_OFFSET)).map(|f| f & !TCP_PSH);
            let next_seq = u32::try_from(prev_flow.payload_len)
                .ok()
                .zip(be32(prev, at(4)))
                .map(|(len, seq)| seq.wrapping_add(len));
            // Ports; ack and data offset; window; urgent pointer and
            // options. Not: sequence number, PSH, checksum.
            same(first, pkt, l4..at(4))
                && same(first, pkt, at(8)..at(TCP_FLAGS_OFFSET))
                && flags_match
                && same(first, pkt, at(14)..at(TCP_CSUM_OFFSET))
                && same(first, pkt, at(18)..flow.hdr_len)
                && next_seq.is_some()
                && next_seq == be32(pkt, at(4))
        }
        // Ports. Not: length, checksum.
        L4::Udp => same(first, pkt, l4..l4.saturating_add(4)),
    }
}

/// A run of adjacent same-flow packets at the head of a send batch, ready
/// to be written as one GSO super-packet: [`header`](Self::header)
/// followed by [`payload`](Self::payload) of each of the first
/// [`count`](Self::count) packets, in order.
///
/// The kernel splits that super-packet back into exactly the original
/// packets: every packet but the last carries `gso_size` payload bytes,
/// TCP sequence numbers are contiguous, IPv4 ids consecutive, and every
/// other header field is identical.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    count: usize,
    hdr_len: usize,
    total_len: usize,
    header: [u8; RUN_HEADER_CAP],
    header_len: usize,
}

impl Run {
    /// How many packets from the head of the batch the run covers (2 to
    /// [`MAX_SEGMENTS`]).
    pub fn count(&self) -> usize {
        self.count
    }

    /// The bytes to write before the payloads: the vnet header followed by
    /// the first packet's IP and L4 headers, patched for the whole run
    /// (lengths, IPv4 header checksum, the partial L4 checksum, and PSH
    /// from the last packet).
    pub fn header(&self) -> &[u8] {
        self.header.get(..self.header_len).unwrap_or(&[])
    }

    /// The payload of one of the run's packets: everything after its IP
    /// and L4 headers. Every packet of the run has the same header length.
    pub fn payload<'a>(&self, packet: &'a [u8]) -> &'a [u8] {
        packet.get(self.hdr_len..).unwrap_or(&[])
    }

    /// The length of the IP super-packet the run is written as (without
    /// the vnet header).
    pub fn total_len(&self) -> usize {
        self.total_len
    }
}

/// Finds the run of packets at the head of `packets` that can be written
/// as one GSO super-packet. UDP runs need the kernel's USO support
/// (`udp_gso`).
///
/// Returns `None` when fewer than two packets qualify; the caller then
/// writes `packets[0]` alone behind [`VNET_HDR_NONE`]. A run stops before
/// any packet that is not a coalescing candidate, belongs to another flow,
/// is not contiguous with the previous one, has more payload than the
/// first, or would exceed [`MAX_SEGMENTS`] packets or 64 KiB (and any IP or
/// UDP length field); it stops after a TCP packet with PSH and after any
/// packet shorter than the first.
pub fn plan_run(packets: &[&[u8]], udp_gso: bool) -> Option<Run> {
    // A singleton cannot form a run; avoid parsing and checksumming it.
    if packets.len() < 2 {
        return None;
    }
    let first: &[u8] = packets.first()?;
    let flow = coalescible(first)?;
    if flow.l4 == L4::Udp && !udp_gso {
        return None;
    }
    let gso_size = flow.payload_len;
    let mut count = 1;
    let mut total = first.len();
    let mut prev = first;
    let mut prev_flow = flow;
    for &pkt in packets.get(1..).unwrap_or(&[]) {
        if count >= MAX_SEGMENTS
            || prev_flow.payload_len < gso_size
            || prev_flow.tcp_flags & TCP_PSH != 0
        {
            break;
        }
        if !candidate_shape_matches(pkt, &flow, gso_size) {
            break;
        }
        let Some(next) = coalescible(pkt) else { break };
        let Some(new_total) = total.checked_add(next.payload_len) else {
            break;
        };
        let fits = next.ip == flow.ip
            && next.l4 == flow.l4
            && next.l4_off == flow.l4_off
            && next.hdr_len == flow.hdr_len
            && next.payload_len <= gso_size
            && lengths_fit(flow.ip, flow.l4, flow.l4_off, new_total);
        if !fits || !continues(first, prev, &prev_flow, pkt, &flow) {
            break;
        }
        count += 1;
        total = new_total;
        prev = pkt;
        prev_flow = next;
    }
    if count < 2 {
        return None;
    }

    let gso_type = match (flow.ip, flow.l4) {
        (Ip::V4, L4::Tcp) => GSO_TCPV4,
        (Ip::V6, L4::Tcp) => GSO_TCPV6,
        (_, L4::Udp) => GSO_UDP_L4,
    };
    let vnet = VirtioNetHdr {
        flags: F_NEEDS_CSUM,
        gso_type,
        hdr_len: u16::try_from(flow.hdr_len).ok()?,
        gso_size: u16::try_from(gso_size).ok()?,
        csum_start: u16::try_from(flow.l4_off).ok()?,
        csum_offset: u16::try_from(flow.l4.csum_offset()).ok()?,
    };
    let header_len = VNET_HDR_LEN.checked_add(flow.hdr_len)?;
    let mut header = [0; RUN_HEADER_CAP];
    copy(header.get_mut(..VNET_HDR_LEN)?, &vnet.encode())?;
    let hdrs = header.get_mut(VNET_HDR_LEN..header_len)?;
    copy(hdrs, first.get(..flow.hdr_len)?)?;

    match flow.ip {
        Ip::V4 => {
            put_be16(hdrs, 2, u16::try_from(total).ok()?)?;
            put_be16(hdrs, 10, 0)?;
            let sum = checksum(hdrs.get(..flow.l4_off)?, 0);
            put_be16(hdrs, 10, sum)?;
        }
        Ip::V6 => put_be16(
            hdrs,
            4,
            u16::try_from(total.checked_sub(IPV6_HDR_LEN)?).ok()?,
        )?,
    }
    let l4_len = total.checked_sub(flow.l4_off)?;
    match flow.l4 {
        L4::Tcp => {
            let flags = flow.tcp_flags | (prev_flow.tcp_flags & TCP_PSH);
            put_byte(hdrs, flow.l4_off.checked_add(TCP_FLAGS_OFFSET)?, flags)?;
        }
        L4::Udp => put_be16(
            hdrs,
            flow.l4_off.checked_add(4)?,
            u16::try_from(l4_len).ok()?,
        )?,
    }
    // NEEDS_CSUM: the field holds the folded (not complemented)
    // pseudo-header sum over the whole run's L4 length.
    let partial = fold(pseudo_sum(hdrs, flow.ip, flow.l4.proto(), l4_len)?);
    put_be16(
        hdrs,
        flow.l4_off.checked_add(flow.l4.csum_offset())?,
        partial,
    )?;

    Some(Run {
        count,
        hdr_len: flow.hdr_len,
        total_len: total,
        header,
        header_len,
    })
}
