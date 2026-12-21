use super::*;

// ---- coalescing --------------------------------------------------------

/// Packets of one flow with `sizes[i]` payload bytes each, contiguous
/// sequence numbers (wrapping) and consecutive IPv4 ids (wrapping). The
/// last packet carries `last_flags`, the others `ACK`.
fn flow(shape: Shape, sizes: &[usize], last_flags: u8) -> Vec<Vec<u8>> {
    flow_with(shape, sizes, ACK, last_flags)
}

fn flow_with(shape: Shape, sizes: &[usize], flags: u8, last_flags: u8) -> Vec<Vec<u8>> {
    let mut seq = 0xffff_f000u32;
    sizes
        .iter()
        .enumerate()
        .map(|(i, &n)| {
            let flags = if i + 1 == sizes.len() {
                last_flags
            } else {
                flags
            };
            let p = build(
                shape,
                0xfff0u16.wrapping_add(i as u16),
                seq,
                flags,
                &payload(n),
            );
            seq = seq.wrapping_add(n as u32);
            p
        })
        .collect()
}

fn refs(packets: &[Vec<u8>]) -> Vec<&[u8]> {
    packets.iter().map(Vec::as_slice).collect()
}

fn run_frame(run: &Run, packets: &[&[u8]]) -> Vec<u8> {
    let mut frame = run.header().to_vec();
    for p in &packets[..run.count()] {
        frame.extend_from_slice(run.payload(p));
    }
    assert_eq!(frame.len(), VNET_HDR_LEN + run.total_len());
    frame
}

fn assert_round_trip(shape: Shape, packets: &[Vec<u8>], count: usize) {
    let r = refs(packets);
    let run = plan_run(&r, true).unwrap_or_else(|| panic!("{shape:?}: no run"));
    assert_eq!(run.count(), count, "{shape:?}");
    let frame = run_frame(&run, &r);
    let hdr = VirtioNetHdr::decode(&frame).unwrap();
    let (l4_off, hdr_len) = shape.offsets();
    assert_eq!(hdr.flags, F_NEEDS_CSUM);
    assert_eq!(hdr.gso_type, shape.gso_type());
    assert_eq!(usize::from(hdr.hdr_len), hdr_len);
    assert_eq!(usize::from(hdr.csum_start), l4_off);
    assert_eq!(usize::from(hdr.csum_offset), shape.l4.csum_offset());
    assert_eq!(usize::from(hdr.gso_size), packets[0].len() - hdr_len);
    assert_eq!(
        split_all(&frame).unwrap(),
        packets[..count].to_vec(),
        "{shape:?}"
    );
}

#[test]
fn split_coalesce_round_trip() {
    let v4_opts = Shape { opts: 2, ..TCP4 };
    for shape in [TCP4, TCP6, UDP4, UDP6, v4_opts] {
        // Equal sizes, then a shorter last packet carrying PSH.
        let mut sizes = vec![1400; 6];
        sizes.push(321);
        let packets = flow(shape, &sizes, ACK | TCP_PSH);
        assert_round_trip(shape, &packets, 7);
        // All equal, no PSH.
        let packets = flow(shape, &[1000; 4], ACK);
        assert_round_trip(shape, &packets, 4);
    }
    // ECE is kept on every segment.
    let packets = flow_with(TCP4, &[500; 3], ACK | ECE, ACK | ECE | TCP_PSH);
    assert_round_trip(TCP4, &packets, 3);
}

/// The NEEDS_CSUM partial sum a run's L4 checksum field must hold,
/// computed naively and only from the original packets: the folded,
/// not complemented, ones' complement sum of the pseudo-header over
/// the whole run's L4 length (the first packet's L4 header plus every
/// packet's payload).
fn naive_partial(shape: Shape, packets: &[Vec<u8>]) -> u16 {
    let (l4_off, hdr_len) = shape.offsets();
    let l4_len: usize =
        (hdr_len - l4_off) + packets.iter().map(|p| p.len() - hdr_len).sum::<usize>();
    let first = &packets[0];
    let (addrs, len_words) = match shape.ip {
        Ip::V4 => (&first[12..20], vec![l4_len as u32]),
        Ip::V6 => (
            &first[8..40],
            vec![(l4_len >> 16) as u32, (l4_len & 0xffff) as u32],
        ),
    };
    let mut sum: u32 = u32::from(shape.l4.proto());
    for word in len_words {
        sum += word;
    }
    for pair in addrs.chunks(2) {
        sum += (u32::from(pair[0]) << 8) | u32::from(pair[1]);
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

/// A coalesced run's header carries, in its L4 checksum field, the
/// pseudo-header partial sum NEEDS_CSUM asks for (checked against an
/// independent naive computation), and completing that checksum over
/// the super-packet, as the kernel or a device would, gives a valid
/// L4 checksum.
#[test]
fn a_run_header_holds_the_pseudo_header_partial_sum() {
    let v4_opts = Shape { opts: 2, ..TCP4 };
    for shape in [TCP4, TCP6, UDP4, UDP6, v4_opts] {
        let mut short_last = vec![1400; 6];
        short_last.push(321);
        let cases = [
            flow(shape, &short_last, ACK | TCP_PSH),
            flow(shape, &[1000; 4], ACK),
            flow(shape, &[7; 3], ACK),
        ];
        for packets in &cases {
            let r = refs(packets);
            let run = plan_run(&r, true).unwrap_or_else(|| panic!("{shape:?}: no run"));
            assert_eq!(run.count(), packets.len(), "{shape:?}");
            let frame = run_frame(&run, &r);
            let (l4_off, _) = shape.offsets();
            let field = VNET_HDR_LEN + l4_off + shape.l4.csum_offset();
            let partial = u16::from_be_bytes([frame[field], frame[field + 1]]);
            assert_eq!(
                partial,
                naive_partial(shape, packets),
                "{shape:?}, {} packets: the partial sum",
                packets.len()
            );
            // NEEDS_CSUM completion: the complemented sum over the L4
            // bytes from `csum_start`, with the partial in the field.
            let mut pkt = frame[VNET_HDR_LEN..].to_vec();
            let l4_csum = ref_checksum(&pkt[l4_off..]);
            pkt[field - VNET_HDR_LEN..field - VNET_HDR_LEN + 2]
                .copy_from_slice(&l4_csum.to_be_bytes());
            assert!(
                ref_valid(&pkt, shape),
                "{shape:?}, {} packets: the completed checksum",
                packets.len()
            );
        }
    }
    // The largest UDP run: 128 segments.
    let packets = flow(UDP6, &[10; MAX_SEGMENTS], 0);
    let r = refs(&packets);
    let run = plan_run(&r, true).expect("a run");
    assert_eq!(run.count(), MAX_SEGMENTS);
    let frame = run_frame(&run, &r);
    let field = VNET_HDR_LEN + 40 + L4::Udp.csum_offset();
    assert_eq!(
        u16::from_be_bytes([frame[field], frame[field + 1]]),
        naive_partial(UDP6, &packets)
    );
}

#[test]
fn run_caps_at_128_segments_and_64_kib() {
    let packets = flow(UDP4, &[10; MAX_SEGMENTS + 5], ACK);
    assert_round_trip(UDP4, &packets, MAX_SEGMENTS);

    // IPv4: total length must stay within 65535.
    let (_, hdr4) = TCP4.offsets();
    let packets = flow(TCP4, &[1448; 50], ACK);
    let run = plan_run(&refs(&packets), true).unwrap();
    let fit = (65_535 - hdr4) / 1448;
    assert_eq!(run.count(), fit);
    assert!(run.total_len() <= 65_535 && run.total_len() + 1448 > 65_535);
    assert_round_trip(TCP4, &packets, fit);

    // IPv6: up to 65536 bytes in total.
    let (_, hdr6) = TCP6.offsets();
    let size = (MAX_PACKET_LEN - hdr6) / 4;
    let packets = flow(TCP6, &[size; 5], ACK);
    let run = plan_run(&refs(&packets), true).unwrap();
    assert_eq!(run.count(), 4);
    assert_eq!(run.total_len(), hdr6 + 4 * size);
    assert_round_trip(TCP6, &packets, 4);
}

#[test]
fn run_stops_after_psh_or_short_packet() {
    // PSH on the 2nd of 4: the run is the first two.
    let mut packets = flow(TCP4, &[800; 4], ACK);
    packets[1] = build(
        TCP4,
        0xfff1,
        0xffff_f000 + 800,
        ACK | TCP_PSH,
        &payload(800),
    );
    assert_round_trip(TCP4, &packets, 2);
    // A short 2nd packet ends the run after it.
    let packets = flow(UDP6, &[800, 500, 800], 0);
    assert_round_trip(UDP6, &packets, 2);
}

#[test]
fn coalescing_refusals() {
    let run_len = |packets: &[Vec<u8>]| plan_run(&refs(packets), true).map(|r| r.count());
    let base = flow(TCP4, &[600; 3], ACK);
    assert_eq!(run_len(&base), Some(3));
    // The prefilter rejects different layouts without full checksum work,
    // yet leaves a valid shorter final segment eligible for coalescing.
    let first = coalescible(&base[0]).expect("valid TCP packet");
    assert!(candidate_shape_matches(&base[1], &first, first.payload_len));
    assert!(!candidate_shape_matches(&base[1][..first.hdr_len], &first, first.payload_len));
    assert!(!candidate_shape_matches(&flow(TCP6, &[600; 2], ACK)[0], &first, first.payload_len));
    assert!(!candidate_shape_matches(&flow(TCP4, &[601; 2], ACK)[0], &first, first.payload_len));
    let shorter = flow(TCP4, &[600, 300], ACK);
    assert!(candidate_shape_matches(&shorter[1], &first, first.payload_len));
    assert_eq!(plan_run(&[], true), None);
    assert_eq!(run_len(&base[..1]), None);

    let udp = flow(UDP4, &[600; 3], 0);
    assert_eq!(plan_run(&refs(&udp), false), None);
    assert_eq!(plan_run(&refs(&udp), true).map(|r| r.count()), Some(3));

    // Rewrites packet `i` at byte `at` and re-checksums it.
    let edit = |i: usize, at: usize, bytes: &[u8], shape: Shape, set: &[Vec<u8>]| {
        let mut set = set.to_vec();
        let p = &mut set[i];
        p[at..at + bytes.len()].copy_from_slice(bytes);
        refresh(p, shape);
        set
    };
    let l4 = 20;
    // Another destination port, a sequence gap, an id gap, another TTL,
    // ack, window, timestamp option.
    assert_eq!(run_len(&edit(1, l4 + 2, &[0, 1], TCP4, &base)), None);
    assert_eq!(run_len(&edit(1, l4 + 4, &[0, 0, 0, 1], TCP4, &base)), None);
    assert_eq!(run_len(&edit(1, 4, &[0, 0], TCP4, &base)), None);
    assert_eq!(run_len(&edit(1, 8, &[63], TCP4, &base)), None);
    assert_eq!(run_len(&edit(1, l4 + 8, &[9], TCP4, &base)), None);
    assert_eq!(run_len(&edit(1, l4 + 14, &[9], TCP4, &base)), None);
    assert_eq!(run_len(&edit(1, l4 + 31, &[8], TCP4, &base)), None);
    assert_eq!(run_len(&edit(2, 1, &[0x03], TCP4, &base)), Some(2)); // TOS/ECN
    // Forbidden flags on the first or a later packet; ECE mismatch.
    for flag in [TCP_SYN, TCP_FIN, TCP_RST, TCP_URG, TCP_CWR] {
        assert_eq!(
            run_len(&edit(0, l4 + 13, &[ACK | flag], TCP4, &base)),
            None,
            "{flag:#x}"
        );
        assert_eq!(
            run_len(&edit(1, l4 + 13, &[ACK | flag], TCP4, &base)),
            None,
            "{flag:#x}"
        );
    }
    assert_eq!(run_len(&edit(1, l4 + 13, &[ACK | ECE], TCP4, &base)), None);
    assert_eq!(
        run_len(&edit(0, l4 + 13, &[ACK | TCP_PSH], TCP4, &base)),
        None
    );
    // Bad checksums (not refreshed).
    let mut bad = base.clone();
    bad[1][l4 + 16] ^= 1;
    assert_eq!(run_len(&bad), None);
    let mut bad = base.clone();
    bad[1][10] ^= 1;
    assert_eq!(run_len(&bad), None);
    // Fragments; a total length that disagrees with the packet length.
    assert_eq!(run_len(&edit(1, 6, &[0x60, 0], TCP4, &base)), None);
    assert_eq!(run_len(&edit(0, 6, &[0x00, 0x01], TCP4, &base)), None);
    let mut padded = base.clone();
    padded[1].push(0);
    assert_eq!(run_len(&padded), None);
    // A bigger second payload; a pure ACK; mixed versions or protocols.
    assert_eq!(run_len(&flow(TCP4, &[600, 601], ACK)), None);
    assert_eq!(run_len(&flow(TCP4, &[0, 0], ACK)), None);
    let mixed = vec![base[0].clone(), flow(TCP6, &[600; 2], ACK)[1].clone()];
    assert_eq!(run_len(&mixed), None);
    let mixed = vec![base[0].clone(), udp[1].clone()];
    assert_eq!(run_len(&mixed), None);
    // Differing IPv4 option lengths.
    let mixed = vec![
        base[0].clone(),
        flow(Shape { opts: 1, ..TCP4 }, &[600; 2], ACK)[1].clone(),
    ];
    assert_eq!(run_len(&mixed), None);
    // IPv6 extension headers are never coalesced.
    assert_eq!(
        run_len(&flow(Shape { opts: 1, ..TCP6 }, &[600; 3], ACK)),
        None
    );
    // UDP: a zero (absent) checksum, another source port, a length
    // field that disagrees.
    let mut zero = udp.clone();
    zero[1][26..28].copy_from_slice(&[0, 0]);
    assert_eq!(run_len(&zero), None);
    assert_eq!(run_len(&edit(1, 20, &[0, 1], UDP4, &udp)), None);
    let mut short_len = udp.clone();
    short_len[1][24..26].copy_from_slice(&100u16.to_be_bytes());
    refresh(&mut short_len[1], UDP4);
    assert_eq!(run_len(&short_len), None);
    // Not IP at all.
    assert_eq!(run_len(&[vec![0x00; 60], vec![0x00; 60]]), None);
    assert_eq!(run_len(&[base[0].clone(), vec![]]), None);
}

/// Recomputes `p`'s IPv4 header and L4 checksums after an edit.
fn refresh(p: &mut [u8], shape: Shape) {
    let (l4_off, _) = shape.offsets();
    if shape.ip == Ip::V4 {
        p[10..12].copy_from_slice(&[0, 0]);
        let sum = ref_checksum(&p[..l4_off]);
        p[10..12].copy_from_slice(&sum.to_be_bytes());
    }
    let field = l4_off + shape.l4.csum_offset();
    p[field..field + 2].copy_from_slice(&[0, 0]);
    let mut data = ref_pseudo(p, shape.ip, shape.l4.proto(), p.len() - l4_off);
    data.extend_from_slice(&p[l4_off..]);
    let mut sum = ref_checksum(&data);
    if shape.l4 == L4::Udp && sum == 0 {
        sum = 0xffff;
    }
    p[field..field + 2].copy_from_slice(&sum.to_be_bytes());
}

// ---- no-panic fuzzing --------------------------------------------------

/// xorshift64: a deterministic, dependency-free generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

fn mutate(rng: &mut Rng, data: &mut Vec<u8>, focus: usize) {
    for _ in 0..=rng.below(4) {
        if data.is_empty() {
            break;
        }
        let at = if rng.below(4) == 0 {
            rng.below(data.len())
        } else {
            rng.below(data.len().min(focus))
        };
        data[at] = rng.byte();
    }
    if rng.below(8) == 0 {
        let len = rng.below(data.len() + 1);
        data.truncate(len);
    }
}

#[test]
fn fuzz_split_never_panics() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut none = super_frame(TCP6, 1, 1, ACK, &payload(900), 1000);
    none[1] = GSO_NONE;
    let bases = [
        super_frame(TCP4, 1, 1, ACK | TCP_PSH, &payload(3000), 1000),
        super_frame(Shape { opts: 3, ..TCP4 }, 1, 1, ACK, &payload(2000), 512),
        super_frame(Shape { opts: 2, ..TCP6 }, 1, 1, ACK, &payload(2500), 700),
        super_frame(UDP4, 1, 0, 0, &payload(1300), 64),
        super_frame(UDP6, 1, 0, 0, &payload(4000), 1232),
        super_frame(TCP6, 0, 0, ACK, &payload(MAX_SEGMENTS), 1),
        none,
    ];
    let mut out = vec![0u8; MAX_PACKET_LEN];
    let mut accepted = 0;
    for _ in 0..20_000 {
        let mut frame = match rng.below(4) {
            0 => (0..rng.below(200)).map(|_| rng.byte()).collect(),
            1 | 2 => {
                let mut f = bases[rng.below(bases.len())].clone();
                mutate(&mut rng, &mut f, VNET_HDR_LEN + 140);
                f
            }
            _ => {
                let mut f = bases[rng.below(bases.len())].clone();
                for b in &mut f[..VNET_HDR_LEN] {
                    *b = rng.byte();
                }
                f
            }
        };
        if rng.below(64) == 0 {
            frame.resize(VNET_HDR_LEN + MAX_PACKET_LEN + rng.below(2), 0);
        }
        let Ok(mut cursor) = SplitCursor::new(&frame) else {
            continue;
        };
        accepted += 1;
        assert!((1..=MAX_PACKET_LEN).contains(&cursor.segments()));
        for step in 0..=cursor.segments() {
            let len = if rng.below(4) == 0 {
                rng.below(1600)
            } else {
                out.len()
            };
            let wrong = rng.below(200) == 0;
            let f = if wrong {
                &frame[..frame.len() / 2]
            } else {
                &frame[..]
            };
            match cursor.write_next(f, &mut out[..len]) {
                Ok(Segment::Packet(n)) => assert!(n <= len && n <= frame.len()),
                Ok(Segment::BufferTooSmall { needed }) => assert!(needed > len),
                Ok(Segment::Done) => break,
                Err(e) => {
                    assert!(wrong, "{e:?}");
                    break;
                }
            }
            assert!(step < cursor.segments());
        }
    }
    assert!(accepted > 100, "fuzz accepted only {accepted} frames");
}

#[test]
fn fuzz_plan_run_never_panics_and_round_trips() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let bases = [
        flow(TCP4, &[700, 700, 700, 300], ACK | TCP_PSH),
        flow(TCP6, &[1000; 4], ACK),
        flow(UDP4, &[400, 400, 400], 0),
        flow(UDP6, &[64; 6], 0),
        flow(Shape { opts: 1, ..TCP4 }, &[100; 3], ACK),
    ];
    let mut runs = 0;
    for _ in 0..20_000 {
        let mut set = bases[rng.below(bases.len())].clone();
        match rng.below(4) {
            0 => {}
            1 => {
                let i = rng.below(set.len());
                mutate(&mut rng, &mut set[i], 80);
            }
            2 => {
                let i = rng.below(set.len());
                set[i] = (0..rng.below(120)).map(|_| rng.byte()).collect();
            }
            _ => {
                let len = rng.below(set.len() + 1);
                set.truncate(len);
            }
        }
        let r = refs(&set);
        let Some(run) = plan_run(&r, rng.below(2) == 0) else {
            continue;
        };
        runs += 1;
        assert!((2..=MAX_SEGMENTS.min(r.len())).contains(&run.count()));
        let frame = run_frame(&run, &r);
        assert_eq!(split_all(&frame).unwrap(), set[..run.count()].to_vec());
    }
    assert!(runs > 100, "fuzz planned only {runs} runs");
}
