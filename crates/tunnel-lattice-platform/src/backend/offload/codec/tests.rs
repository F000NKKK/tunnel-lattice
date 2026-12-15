use super::*;

const ACK: u8 = 0x10;
const ECE: u8 = 0x40;
const SRC4: [u8; 4] = [10, 0, 0, 1];
const DST4: [u8; 4] = [10, 0, 0, 2];
const SRC6: [u8; 16] = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
const DST6: [u8; 16] = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];

/// An independent, deliberately naive RFC 1071 checksum (16-bit words,
/// fold after every add) to check the module's optimized one against.
fn ref_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for pair in data.chunks(2) {
        let word = (u32::from(pair[0]) << 8) | u32::from(*pair.get(1).unwrap_or(&0));
        sum += word;
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
    }
    !(sum as u16)
}

fn ref_pseudo(pkt: &[u8], ip: Ip, proto: u8, l4_len: usize) -> Vec<u8> {
    let mut p = Vec::new();
    match ip {
        Ip::V4 => {
            p.extend_from_slice(&pkt[12..20]);
            p.extend_from_slice(&[0, proto]);
            p.extend_from_slice(&(l4_len as u16).to_be_bytes());
        }
        Ip::V6 => {
            p.extend_from_slice(&pkt[8..40]);
            p.extend_from_slice(&(l4_len as u32).to_be_bytes());
            p.extend_from_slice(&[0, 0, 0, proto]);
        }
    }
    p
}

/// Whether `pkt`'s IPv4 header and L4 checksums verify with the
/// reference implementation.
fn ref_valid(pkt: &[u8], shape: Shape) -> bool {
    let (l4_off, _) = shape.offsets();
    if shape.ip == Ip::V4 && ref_checksum(&pkt[..l4_off]) != 0 {
        return false;
    }
    let mut data = ref_pseudo(pkt, shape.ip, shape.l4.proto(), pkt.len() - l4_off);
    data.extend_from_slice(&pkt[l4_off..]);
    ref_checksum(&data) == 0
}

/// One packet layout: IP version, L4 protocol and the number of IPv4
/// option words / IPv6 hop-by-hop 8-byte units.
#[derive(Clone, Copy, Debug)]
struct Shape {
    ip: Ip,
    l4: L4,
    opts: usize,
}

const TCP4: Shape = Shape {
    ip: Ip::V4,
    l4: L4::Tcp,
    opts: 0,
};
const TCP6: Shape = Shape {
    ip: Ip::V6,
    l4: L4::Tcp,
    opts: 0,
};
const UDP4: Shape = Shape {
    ip: Ip::V4,
    l4: L4::Udp,
    opts: 0,
};
const UDP6: Shape = Shape {
    ip: Ip::V6,
    l4: L4::Udp,
    opts: 0,
};

impl Shape {
    /// (L4 offset, IP+L4 header length). TCP carries 12 option bytes.
    fn offsets(self) -> (usize, usize) {
        let l3 = match self.ip {
            Ip::V4 => 20 + 4 * self.opts,
            Ip::V6 => 40 + 8 * self.opts,
        };
        let l4 = match self.l4 {
            L4::Tcp => 32,
            L4::Udp => 8,
        };
        (l3, l3 + l4)
    }

    fn gso_type(self) -> u8 {
        match (self.ip, self.l4) {
            (Ip::V4, L4::Tcp) => GSO_TCPV4,
            (Ip::V6, L4::Tcp) => GSO_TCPV6,
            (_, L4::Udp) => GSO_UDP_L4,
        }
    }
}

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 + 3) as u8).collect()
}

/// Builds one packet from scratch with correct lengths and checksums
/// (computed with the reference checksum). `id` is ignored for IPv6,
/// `seq` and `flags` for UDP. An IPv4 total length above 65535 is
/// written as 0.
fn build(shape: Shape, id: u16, seq: u32, flags: u8, data: &[u8]) -> Vec<u8> {
    let proto = shape.l4.proto();
    let mut p = Vec::new();
    match shape.ip {
        Ip::V4 => {
            let ihl = 5 + shape.opts as u8;
            p.extend_from_slice(&[0x40 | ihl, 0x02, 0, 0]);
            p.extend_from_slice(&id.to_be_bytes());
            p.extend_from_slice(&[0x40, 0, 64, proto, 0, 0]);
            p.extend_from_slice(&SRC4);
            p.extend_from_slice(&DST4);
            p.extend(std::iter::repeat_n(1u8, 4 * shape.opts));
        }
        Ip::V6 => {
            let next = if shape.opts > 0 {
                IPV6_HOP_BY_HOP
            } else {
                proto
            };
            p.extend_from_slice(&[0x60, 0x01, 0x23, 0x45, 0, 0, next, 64]);
            p.extend_from_slice(&SRC6);
            p.extend_from_slice(&DST6);
            if shape.opts > 0 {
                let n = 8 * shape.opts;
                // Next header, length in 8-byte units minus one, then
                // one PadN option filling the rest.
                p.extend_from_slice(&[proto, (shape.opts - 1) as u8, 1, (n - 4) as u8]);
                p.extend(std::iter::repeat_n(0u8, n - 4));
            }
        }
    }
    let (l4_off, _) = shape.offsets();
    assert_eq!(p.len(), l4_off);
    match shape.l4 {
        L4::Tcp => {
            p.extend_from_slice(&40000u16.to_be_bytes());
            p.extend_from_slice(&5201u16.to_be_bytes());
            p.extend_from_slice(&seq.to_be_bytes());
            p.extend_from_slice(&0x0102_0304u32.to_be_bytes());
            p.extend_from_slice(&[0x80, flags, 0x20, 0x00, 0, 0, 0, 0]);
            // NOP, NOP, timestamps.
            p.extend_from_slice(&[1, 1, 8, 10, 0, 0, 0, 7, 0, 0, 0, 9]);
        }
        L4::Udp => {
            p.extend_from_slice(&40000u16.to_be_bytes());
            p.extend_from_slice(&4789u16.to_be_bytes());
            p.extend_from_slice(&[0, 0, 0, 0]);
        }
    }
    p.extend_from_slice(data);
    let len = p.len();
    match shape.ip {
        Ip::V4 => {
            let total = u16::try_from(len).unwrap_or(0);
            p[2..4].copy_from_slice(&total.to_be_bytes());
            let sum = ref_checksum(&p[..l4_off]);
            p[10..12].copy_from_slice(&sum.to_be_bytes());
        }
        Ip::V6 => {
            p[4..6].copy_from_slice(&((len - 40) as u16).to_be_bytes());
        }
    }
    if shape.l4 == L4::Udp {
        p[l4_off + 4..l4_off + 6].copy_from_slice(&((len - l4_off) as u16).to_be_bytes());
    }
    let mut data = ref_pseudo(&p, shape.ip, proto, len - l4_off);
    data.extend_from_slice(&p[l4_off..]);
    let mut sum = ref_checksum(&data);
    if shape.l4 == L4::Udp && sum == 0 {
        sum = 0xffff;
    }
    let field = l4_off + shape.l4.csum_offset();
    p[field..field + 2].copy_from_slice(&sum.to_be_bytes());
    p
}

/// Builds the frame the kernel would hand a reader: the vnet header
/// and the super-packet, whose L4 checksum field holds the partial
/// pseudo-header sum.
fn super_frame(
    shape: Shape,
    id: u16,
    seq: u32,
    flags: u8,
    data: &[u8],
    gso_size: u16,
) -> Vec<u8> {
    let mut pkt = build(shape, id, seq, flags, data);
    let (l4_off, hdr_len) = shape.offsets();
    let partial = !ref_checksum(&ref_pseudo(
        &pkt,
        shape.ip,
        shape.l4.proto(),
        pkt.len() - l4_off,
    ));
    let field = l4_off + shape.l4.csum_offset();
    pkt[field..field + 2].copy_from_slice(&partial.to_be_bytes());
    let hdr = VirtioNetHdr {
        flags: F_NEEDS_CSUM,
        gso_type: shape.gso_type(),
        hdr_len: hdr_len as u16,
        gso_size,
        csum_start: l4_off as u16,
        csum_offset: shape.l4.csum_offset() as u16,
    };
    [hdr.encode().as_slice(), &pkt].concat()
}

/// The packets the kernel's segmentation would produce, built from
/// scratch.
fn expected(
    shape: Shape,
    id: u16,
    seq: u32,
    flags: u8,
    data: &[u8],
    gso: usize,
) -> Vec<Vec<u8>> {
    let n = data.len().div_ceil(gso);
    data.chunks(gso)
        .enumerate()
        .map(|(k, chunk)| {
            let mut f = flags;
            if k + 1 < n {
                f &= !(TCP_FIN | TCP_PSH);
            }
            if k > 0 {
                f &= !TCP_CWR;
            }
            build(
                shape,
                id.wrapping_add(k as u16),
                seq.wrapping_add((k * gso) as u32),
                f,
                chunk,
            )
        })
        .collect()
}

fn split_all(frame: &[u8]) -> Result<Vec<Vec<u8>>, DropReason> {
    let mut cursor = SplitCursor::new(frame)?;
    let mut out = vec![0u8; MAX_PACKET_LEN];
    let mut packets = Vec::new();
    loop {
        match cursor.write_next(frame, &mut out)? {
            Segment::Packet(n) => packets.push(out[..n].to_vec()),
            Segment::Done => break,
            Segment::BufferTooSmall { needed } => panic!("full buffer too small for {needed}"),
        }
    }
    assert!(cursor.is_finished());
    assert_eq!(packets.len(), cursor.segments());
    Ok(packets)
}

fn assert_golden(shape: Shape, id: u16, seq: u32, flags: u8, data_len: usize, gso: usize) {
    let data = payload(data_len);
    let frame = super_frame(shape, id, seq, flags, &data, gso as u16);
    let got = split_all(&frame).unwrap();
    let want = expected(shape, id, seq, flags, &data, gso);
    assert_eq!(got.len(), want.len(), "{shape:?}");
    for (k, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g, w, "{shape:?} segment {k}");
        assert!(ref_valid(g, shape), "{shape:?} segment {k} checksums");
    }
}

fn frame_with(hdr: VirtioNetHdr, pkt: &[u8]) -> Vec<u8> {
    [hdr.encode().as_slice(), pkt].concat()
}

fn gso_hdr(shape: Shape, gso_size: u16) -> VirtioNetHdr {
    let (l4_off, hdr_len) = shape.offsets();
    VirtioNetHdr {
        flags: F_NEEDS_CSUM,
        gso_type: shape.gso_type(),
        hdr_len: hdr_len as u16,
        gso_size,
        csum_start: l4_off as u16,
        csum_offset: shape.l4.csum_offset() as u16,
    }
}

// ---- header and checksum ------------------------------------------

#[test]
fn header_decode_table() {
    let hdr = VirtioNetHdr {
        flags: F_NEEDS_CSUM | F_DATA_VALID,
        gso_type: GSO_TCPV4 | GSO_ECN,
        hdr_len: 0x0102,
        gso_size: 1448,
        csum_start: 20,
        csum_offset: 16,
    };
    let bytes = hdr.encode();
    assert_eq!(VirtioNetHdr::decode(&bytes), Ok(hdr));
    let mut longer = bytes.to_vec();
    longer.extend_from_slice(&[0xaa; 5]);
    assert_eq!(VirtioNetHdr::decode(&longer), Ok(hdr));
    assert_eq!(
        VirtioNetHdr::decode(&bytes[..9]),
        Err(DropReason::ShortHeader)
    );
    assert_eq!(VirtioNetHdr::decode(&[]), Err(DropReason::ShortHeader));
    assert_eq!(
        VirtioNetHdr::decode(&VNET_HDR_NONE),
        Ok(VirtioNetHdr::default())
    );
    #[cfg(target_endian = "little")]
    assert_eq!(bytes, [0x03, 0x81, 0x02, 0x01, 0xa8, 0x05, 20, 0, 16, 0]);
    #[cfg(target_endian = "big")]
    assert_eq!(bytes, [0x03, 0x81, 0x01, 0x02, 0x05, 0xa8, 0, 20, 0, 16]);
}

#[test]
fn checksum_known_vector_and_reference_agreement() {
    // The textbook IPv4 header whose checksum is 0xb861.
    let mut header = [
        0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0x00, 0x00, 0xc0, 0xa8,
        0x00, 0x01, 0xc0, 0xa8, 0x00, 0xc7,
    ];
    assert_eq!(checksum(&header, 0), 0xb861);
    header[10..12].copy_from_slice(&0xb861u16.to_be_bytes());
    assert_eq!(checksum(&header, 0), 0);

    assert_eq!(checksum(&[], 0), 0xffff);
    assert_eq!(fold(0x1_fffe), 0xffff);
    assert_eq!(fold(u64::MAX), 0xffff);
    for len in 0..64 {
        let data = payload(len * 37 % 1500 + len);
        assert_eq!(
            checksum(&data, 0),
            ref_checksum(&data),
            "len {}",
            data.len()
        );
        // An initial accumulator equals summing it as leading words.
        let initial = sum_words(&[0x12, 0x34, 0x56, 0x78], 0);
        let mut joined = vec![0x12, 0x34, 0x56, 0x78];
        joined.extend_from_slice(&data);
        assert_eq!(checksum(&data, initial), ref_checksum(&joined));
    }
}

// ---- golden split vectors ------------------------------------------

#[test]
fn split_tcpv4_golden_with_fin_psh_cwr() {
    // 3 segments, the last short; FIN/PSH only last, CWR only first.
    let flags = ACK | ECE | TCP_CWR | TCP_PSH | TCP_FIN;
    assert_golden(TCP4, 0xfffe, 0xffff_ff00, flags, 1448 * 2 + 100, 1448);
}

#[test]
fn split_tcpv6_golden() {
    assert_golden(TCP6, 0, 0x1000_0000, ACK | TCP_PSH, 1440 * 5, 1440);
}

#[test]
fn split_udpv4_and_udpv6_golden() {
    assert_golden(UDP4, 0x00ff, 0, 0, 1200 * 3 + 17, 1200);
    assert_golden(UDP6, 0, 0, 0, 1232 * 4, 1232);
}

#[test]
fn split_copies_ipv4_options_and_ipv6_extension_headers() {
    let tcp4_opts = Shape { opts: 10, ..TCP4 };
    let udp4_opts = Shape { opts: 1, ..UDP4 };
    let tcp6_ext = Shape { opts: 1, ..TCP6 };
    let udp6_ext = Shape { opts: 3, ..UDP6 };
    assert_golden(tcp4_opts, 7, 1, ACK, 1000 * 3 + 1, 1000);
    assert_golden(udp4_opts, 7, 0, 0, 500 * 2, 500);
    assert_golden(tcp6_ext, 0, 99, ACK | TCP_PSH, 1300 * 4 + 5, 1300);
    assert_golden(udp6_ext, 0, 0, 0, 700 * 3, 700);

    // Destination options after hop-by-hop: walk the whole chain.
    let mut pkt = build(Shape { opts: 2, ..UDP6 }, 0, 0, 0, &payload(64));
    // Shrink hop-by-hop to 8 bytes pointing at an 8-byte dest-opts
    // header (each holding one 4-byte PadN), followed by UDP.
    pkt[40..44].copy_from_slice(&[IPV6_DEST_OPTS, 0, 1, 4]);
    pkt[48..52].copy_from_slice(&[PROTO_UDP, 0, 1, 4]);
    let hdr = gso_hdr(Shape { opts: 2, ..UDP6 }, 32);
    assert_eq!(
        SplitCursor::new(&frame_with(hdr, &pkt)).map(|c| c.segments()),
        Ok(2)
    );
}

#[test]
fn split_ecn_gso_bit_is_accepted() {
    let data = payload(300);
    let mut frame = super_frame(TCP4, 1, 1, ACK | TCP_CWR, &data, 100);
    frame[1] |= GSO_ECN;
    assert_eq!(
        split_all(&frame).unwrap(),
        expected(TCP4, 1, 1, ACK | TCP_CWR, &data, 100)
    );
}

// ---- non-GSO frames --------------------------------------------------

#[test]
fn needs_csum_completion_on_non_gso_frames() {
    for shape in [TCP4, UDP6, Shape { opts: 2, ..TCP6 }] {
        let pkt = build(shape, 3, 77, ACK, &payload(333));
        let mut partial = super_frame(shape, 3, 77, ACK, &payload(333), 1000);
        partial[1] = GSO_NONE; // a non-GSO packet with a partial checksum
        assert_ne!(&partial[VNET_HDR_LEN..], pkt.as_slice());
        assert_eq!(split_all(&partial).unwrap(), vec![pkt.clone()], "{shape:?}");
    }
}

#[test]
fn non_gso_frames_without_needs_csum_are_copied_verbatim() {
    let junk: Vec<u8> = (0..77u8).collect();
    for flags in [0, F_DATA_VALID] {
        let hdr = VirtioNetHdr {
            flags,
            ..VirtioNetHdr::default()
        };
        assert_eq!(
            split_all(&frame_with(hdr, &junk)).unwrap(),
            vec![junk.clone()]
        );
    }
    let pkt = build(TCP4, 1, 1, ACK, &payload(10));
    assert_eq!(
        split_all(&[VNET_HDR_NONE.as_slice(), &pkt].concat()).unwrap(),
        vec![pkt]
    );
}

// ---- rejections ------------------------------------------------------

#[test]
fn rejects_every_malformed_frame() {
    use DropReason::*;
    let data = payload(3000);
    let tcp4 = super_frame(TCP4, 1, 1, ACK, &data, 1000);
    let tcp6 = super_frame(TCP6, 1, 1, ACK, &data, 1000);
    let udp4 = super_frame(UDP4, 1, 1, 0, &data, 1000);
    let new = |f: &[u8]| SplitCursor::new(f).map(|c| c.segments());
    let patched = |base: &[u8], at: usize, bytes: &[u8]| {
        let mut f = base.to_vec();
        f[at..at + bytes.len()].copy_from_slice(bytes);
        f
    };
    let pkt4 = &tcp4[VNET_HDR_LEN..];
    let hdr4 = gso_hdr(TCP4, 1000);

    assert_eq!(new(&tcp4), Ok(3));
    assert_eq!(new(&tcp4[..9]), Err(ShortHeader));
    assert_eq!(new(&[]), Err(ShortHeader));
    assert_eq!(new(&VNET_HDR_NONE), Err(EmptyPacket));
    assert_eq!(
        new(&vec![0u8; VNET_HDR_LEN + MAX_PACKET_LEN + 1]),
        Err(Oversized)
    );
    for gso_type in [2, 3, 6, 0x7f, 0xff] {
        assert_eq!(
            new(&patched(&tcp4, 1, &[gso_type])),
            Err(UnknownGsoType),
            "{gso_type}"
        );
    }
    assert_eq!(
        new(&patched(&tcp4, 0, &[F_DATA_VALID])),
        Err(MissingNeedsCsum)
    );
    assert_eq!(new(&patched(&tcp4, 1, &[GSO_TCPV6])), Err(VersionMismatch));
    assert_eq!(new(&patched(&tcp6, 1, &[GSO_TCPV4])), Err(VersionMismatch));
    assert_eq!(
        new(&patched(&udp4, VNET_HDR_LEN, &[0x55])),
        Err(VersionMismatch)
    );
    assert_eq!(
        new(&patched(&tcp4, VNET_HDR_LEN, &[0x44])),
        Err(BadIpHeader)
    );
    assert_eq!(new(&frame_with(hdr4, &[0x4f; 40])), Err(BadIpHeader));
    assert_eq!(new(&frame_with(hdr4, &pkt4[..1])), Err(BadIpHeader));
    assert_eq!(
        new(&frame_with(
            gso_hdr(TCP6, 1000),
            &tcp6[VNET_HDR_LEN..][..39]
        )),
        Err(BadIpHeader)
    );
    // A hop-by-hop header whose length runs past the packet.
    let mut hbh = build(Shape { opts: 1, ..UDP6 }, 0, 0, 0, &payload(16));
    hbh[41] = 200;
    assert_eq!(
        new(&frame_with(gso_hdr(Shape { opts: 1, ..UDP6 }, 8), &hbh)),
        Err(BadIpHeader)
    );
    assert_eq!(
        new(&patched(&tcp4, VNET_HDR_LEN + 9, &[PROTO_UDP])),
        Err(ProtocolMismatch)
    );
    assert_eq!(
        new(&patched(&tcp6, VNET_HDR_LEN + 6, &[43])),
        Err(ProtocolMismatch)
    );
    assert_eq!(
        new(&patched(&tcp4, VNET_HDR_LEN + 6, &[0x20, 0])),
        Err(Fragmented)
    );
    assert_eq!(
        new(&patched(&tcp4, VNET_HDR_LEN + 6, &[0x00, 0x08])),
        Err(Fragmented)
    );
    let at = 6; // csum_start
    assert_eq!(
        new(&patched(&tcp4, at, &0u16.to_ne_bytes())),
        Err(CsumStartMismatch)
    );
    assert_eq!(
        new(&patched(&tcp4, at, &24u16.to_ne_bytes())),
        Err(CsumStartMismatch)
    );
    assert_eq!(
        new(&patched(&tcp4, at, &u16::MAX.to_ne_bytes())),
        Err(CsumStartMismatch)
    );
    let at = 8; // csum_offset
    assert_eq!(
        new(&patched(&tcp4, at, &6u16.to_ne_bytes())),
        Err(CsumOffsetMismatch)
    );
    assert_eq!(
        new(&patched(&udp4, at, &16u16.to_ne_bytes())),
        Err(CsumOffsetMismatch)
    );
    let tcp_doff = VNET_HDR_LEN + 20 + 12;
    assert_eq!(new(&patched(&tcp4, tcp_doff, &[0x40])), Err(BadL4Header));
    assert_eq!(new(&patched(&tcp4, tcp_doff, &[0x00])), Err(BadL4Header));
    assert_eq!(
        new(&frame_with(hdr4, &pkt4[..20 + 12])),
        Err(L4HeaderOutOfRange)
    );
    assert_eq!(
        new(&frame_with(hdr4, &pkt4[..20 + 31])),
        Err(L4HeaderOutOfRange)
    );
    assert_eq!(
        new(&frame_with(gso_hdr(UDP4, 8), &pkt4[..20 + 7])),
        Err(ProtocolMismatch)
    );
    let udp_pkt4 = &udp4[VNET_HDR_LEN..];
    assert_eq!(
        new(&frame_with(gso_hdr(UDP4, 8), &udp_pkt4[..20 + 7])),
        Err(L4HeaderOutOfRange)
    );
    assert_eq!(
        new(&patched(&tcp4, 4, &0u16.to_ne_bytes())),
        Err(ZeroGsoSize)
    );
    assert_eq!(new(&frame_with(hdr4, &pkt4[..52])), Err(EmptyPayload));
    // Non-GSO checksum offload range.
    let none = |start: u16, offset: u16| VirtioNetHdr {
        flags: F_NEEDS_CSUM,
        csum_start: start,
        csum_offset: offset,
        ..VirtioNetHdr::default()
    };
    assert_eq!(new(&frame_with(none(0, 18), &[0; 20])), Ok(1));
    assert_eq!(new(&frame_with(none(0, 19), &[0; 20])), Err(CsumOutOfRange));
    assert_eq!(new(&frame_with(none(20, 0), &[0; 20])), Err(CsumOutOfRange));
    assert_eq!(
        new(&frame_with(none(u16::MAX, u16::MAX), &[0; 20])),
        Err(CsumOutOfRange)
    );
}

#[test]
fn frame_mismatch_ends_the_cursor() {
    let frame = super_frame(TCP4, 1, 1, ACK, &payload(3000), 1000);
    let mut cursor = SplitCursor::new(&frame).unwrap();
    let mut out = vec![0u8; 2000];
    assert_eq!(
        cursor.write_next(&frame[..frame.len() - 1], &mut out),
        Err(DropReason::FrameMismatch)
    );
    assert!(cursor.is_finished());
    assert_eq!(cursor.write_next(&frame, &mut out), Ok(Segment::Done));
    // A same-length but different frame cannot cause a panic either.
    let mut cursor = SplitCursor::new(&frame).unwrap();
    let junk = vec![0xffu8; frame.len()];
    for _ in 0..4 {
        let _ = cursor.write_next(&junk, &mut out);
    }
}

// ---- boundaries ------------------------------------------------------

#[test]
fn gso_size_edges() {
    // gso_size equal to, one below and above the payload.
    assert_golden(TCP4, 1, 1, ACK | TCP_FIN | TCP_PSH, 1000, 1000);
    assert_golden(TCP4, 1, 1, ACK | TCP_FIN | TCP_PSH, 1000, 999);
    assert_golden(UDP6, 0, 0, 0, 1000, 1001);
    assert_golden(UDP4, 0, 0, 0, 1000, usize::from(u16::MAX));
    // The send-side coalescing cap does not bound receiving: more than
    // 128 one-byte (or small) segments split like any other frame.
    assert_golden(TCP6, 0, 5, ACK, MAX_SEGMENTS, 1);
    assert_golden(TCP6, 0, 5, ACK, MAX_SEGMENTS + 1, 1);
    assert_golden(UDP4, 0, 0, 0, MAX_SEGMENTS * 3 + 1, 3);
}

/// A TCP super-packet with a small MSS splits into far more than
/// [`MAX_SEGMENTS`] segments, all delivered: the receive side has no
/// segment cap. Covers a near-64 KiB IPv4 frame at an MSS of 88 (the
/// kernel's `TCP_MIN_MSS`), with sequence-number and IPv4-id wraparound,
/// and the extreme of one-byte segments.
#[test]
fn receive_split_is_not_capped_at_the_coalescing_limit() {
    let (_, hdr4) = TCP4.offsets();
    let data_len = 65_535 - hdr4;
    let count = data_len.div_ceil(88);
    assert!(count > MAX_SEGMENTS * 5, "{count}");
    assert_golden(
        TCP4,
        u16::MAX - 3,
        u32::MAX - 1000,
        ACK | TCP_PSH,
        data_len,
        88,
    );
    assert_golden(UDP6, 0, 0, 0, 4000, 1);
    let frame = super_frame(TCP4, 0, 1, ACK, &payload(data_len), 88);
    assert_eq!(SplitCursor::new(&frame).map(|c| c.segments()), Ok(count));
}

#[test]
fn sixty_four_kib_boundaries() {
    // Exactly 65536 packet bytes (IPv6 payload length 65496) splits.
    let (_, hdr6) = TCP6.offsets();
    let data = payload(MAX_PACKET_LEN - hdr6);
    let frame = super_frame(TCP6, 0, 9, ACK, &data, 1440);
    assert_eq!(frame.len(), VNET_HDR_LEN + MAX_PACKET_LEN);
    assert_golden(TCP6, 0, 9, ACK, data.len(), 1440);
    // One byte more fills the staging sentinel.
    let mut over = frame.clone();
    over.push(0);
    assert_eq!(over.len(), STAGING_LEN);
    assert_eq!(SplitCursor::new(&over), Err(DropReason::Oversized));
    // The largest IPv4 packet (65535) splits; a single 65536-byte IPv4
    // segment cannot be expressed in the total-length field.
    let (_, hdr4) = TCP4.offsets();
    assert_golden(TCP4, 9, 9, ACK, 65_535 - hdr4, 1448);
    let frame = super_frame(TCP4, 9, 9, ACK, &payload(MAX_PACKET_LEN - hdr4), u16::MAX);
    assert_eq!(SplitCursor::new(&frame), Err(DropReason::SegmentTooLarge));
    let (_, hdr_u4) = UDP4.offsets();
    let frame = super_frame(UDP4, 9, 0, 0, &payload(MAX_PACKET_LEN - hdr_u4), u16::MAX);
    assert_eq!(SplitCursor::new(&frame), Err(DropReason::SegmentTooLarge));
}

#[test]
fn short_buffer_drops_only_the_current_segment() {
    let data = payload(2500);
    let frame = super_frame(TCP4, 1, 1, ACK, &data, 1000);
    let want = expected(TCP4, 1, 1, ACK, &data, 1000);
    let mut cursor = SplitCursor::new(&frame).unwrap();
    assert_eq!(cursor.remaining(), 3);
    let mut out = vec![0u8; 2000];
    let needed = want[0].len();
    assert_eq!(
        cursor.write_next(&frame, &mut out[..needed - 1]),
        Ok(Segment::BufferTooSmall { needed })
    );
    assert_eq!(cursor.remaining(), 2);
    assert_eq!(
        cursor.write_next(&frame, &mut out),
        Ok(Segment::Packet(want[1].len()))
    );
    assert_eq!(&out[..want[1].len()], want[1].as_slice());
    // The last (short) segment fits a buffer of exactly its length.
    let last = want[2].len();
    assert_eq!(
        cursor.write_next(&frame, &mut out[..last]),
        Ok(Segment::Packet(last))
    );
    assert_eq!(&out[..last], want[2].as_slice());
    assert_eq!(cursor.write_next(&frame, &mut out), Ok(Segment::Done));
    assert!(cursor.is_finished());

    let mut idle = SplitCursor::IDLE;
    assert!(idle.is_finished());
    assert_eq!(idle.write_next(&frame, &mut out), Ok(Segment::Done));
}

/// `next_len` sizes the next segment without consuming it: asking any
/// number of times leaves the cursor where it was, and the length is
/// exactly what `write_next` then produces. `None` once finished.
#[test]
fn next_len_sizes_the_next_segment_without_consuming_it() {
    let data = payload(2500);
    let frame = super_frame(TCP4, 1, 1, ACK, &data, 1000);
    let want = expected(TCP4, 1, 1, ACK, &data, 1000);
    let mut cursor = SplitCursor::new(&frame).unwrap();
    let mut out = vec![0u8; 2000];
    for packet in &want {
        assert_eq!(cursor.next_len(), Some(packet.len()));
        assert_eq!(cursor.next_len(), Some(packet.len()), "asking again");
        let remaining = cursor.remaining();
        assert_eq!(
            cursor.write_next(&frame, &mut out),
            Ok(Segment::Packet(packet.len()))
        );
        assert_eq!(cursor.remaining(), remaining - 1);
    }
    assert_eq!(cursor.next_len(), None);
    assert_eq!(SplitCursor::IDLE.next_len(), None);

    // A non-GSO frame: one packet, the frame without its header.
    let plain = [VNET_HDR_NONE.as_slice(), &[0x45u8; 20]].concat();
    let cursor = SplitCursor::new(&plain).unwrap();
    assert_eq!(cursor.next_len(), Some(20));
}

mod coalescing;
