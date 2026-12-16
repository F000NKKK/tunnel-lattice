//! Privileged Windows CI: round-trip UDP through both native Wintun rings
//! without tun-rs or an external endpoint.

use super::{Adapter, Api, ManagedSession, SharedSession, WindowsDevice};
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
    os::windows::io::AsRawSocket,
    path::Path,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    NetworkManagement::{
        IpHelper::{
            CreateUnicastIpAddressEntry, DeleteUnicastIpAddressEntry, GetUnicastIpAddressEntry,
            InitializeUnicastIpAddressEntry, MIB_UNICASTIPADDRESS_ROW,
        },
        Ndis::NET_LUID_LH,
    },
    Networking::WinSock::{
        AF_INET, IN_ADDR, IN_ADDR_0, IP_UNICAST_IF, IPPROTO_IP, IpDadStatePreferred,
        IpDadStateTentative, IpPrefixOriginManual, IpSuffixOriginManual, SOCKADDR_IN,
        SOCKADDR_INET, WSAGetLastError, setsockopt,
    },
};

const LOCAL: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
const PEER: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 2);
const PORT: u16 = 47791;

struct TestAddress(MIB_UNICASTIPADDRESS_ROW);

fn status(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

impl TestAddress {
    fn create(luid: NET_LUID_LH) -> io::Result<Self> {
        let mut row = MIB_UNICASTIPADDRESS_ROW::default();
        // SAFETY: IP Helper receives writable storage for its documented row.
        unsafe { InitializeUnicastIpAddressEntry(&mut row) };
        row.InterfaceLuid = luid;
        row.Address = SOCKADDR_INET {
            Ipv4: SOCKADDR_IN {
                sin_family: AF_INET,
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(LOCAL.octets()),
                    },
                },
                ..SOCKADDR_IN::default()
            },
        };
        row.PrefixOrigin = IpPrefixOriginManual;
        row.SuffixOrigin = IpSuffixOriginManual;
        row.OnLinkPrefixLength = 30;
        // SAFETY: the initialized row selects only our new Wintun adapter.
        status(unsafe { CreateUnicastIpAddressEntry(&row) })?;
        Ok(Self(row))
    }

    fn ready_index(&self) -> u32 {
        let until = Instant::now() + Duration::from_secs(12);
        loop {
            let mut row = self.0;
            // SAFETY: a writable copy selects the address owned by this guard.
            status(unsafe { GetUnicastIpAddressEntry(&mut row) }).unwrap();
            if row.DadState == IpDadStatePreferred {
                assert_ne!(row.InterfaceIndex, 0);
                return row.InterfaceIndex;
            }
            assert_eq!(row.DadState, IpDadStateTentative);
            assert!(
                Instant::now() < until,
                "Wintun test address stayed tentative"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for TestAddress {
    fn drop(&mut self) {
        // SAFETY: this is the exact address created on the test-only adapter.
        // Closing the adapter also removes its addresses if deletion fails.
        let _ = unsafe { DeleteUnicastIpAddressEntry(&self.0) };
    }
}

fn restrict_to_adapter(socket: &UdpSocket, index: u32) -> io::Result<()> {
    let value = index.to_be_bytes();
    // SAFETY: the borrowed socket is live. IP_UNICAST_IF accepts one
    // network-byte-order DWORD containing the outbound interface index.
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as _,
            IPPROTO_IP,
            IP_UNICAST_IF,
            value.as_ptr(),
            value.len() as i32,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        // SAFETY: fetch the Winsock error on the same thread as the failed call.
        Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
    }
}

fn received_udp(frame: &[u8], local_port: u16, payload: &[u8]) -> bool {
    if frame.len() < 20
        || frame[0] >> 4 != 4
        || frame[9] != 17
        || frame[12..16] != LOCAL.octets()
        || frame[16..20] != PEER.octets()
    {
        return false;
    }
    let offset = usize::from(frame[0] & 15) * 4;
    let end = usize::from(u16::from_be_bytes([frame[2], frame[3]]));
    if offset < 20 || end > frame.len() || end < offset + 8 {
        return false;
    }
    let udp = &frame[offset..end];
    udp[..2] == local_port.to_be_bytes()
        && udp[2..4] == PORT.to_be_bytes()
        && usize::from(u16::from_be_bytes([udp[4], udp[5]])) == udp.len()
        && &udp[8..] == payload
}

// Only called for a checked IPv4/UDP probe, not an arbitrary ring packet.
fn reply_to_probe(frame: &mut [u8]) {
    let header = usize::from(frame[0] & 15) * 4;
    frame[12..20].rotate_left(4);
    frame[header..header + 4].rotate_left(2);
    frame[10..12].fill(0);
    let sum = frame[..header]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u32::from(u16::from_be_bytes(*pair)))
        .sum::<u32>();
    let sum = (sum & 0xffff) + (sum >> 16);
    let checksum = !(((sum & 0xffff) + (sum >> 16)) as u16);
    frame[10..12].copy_from_slice(&checksum.to_be_bytes());
    // UDP checksum zero is permitted for IPv4.
    frame[header + 6..header + 8].fill(0);
    // Make the returned payload distinguishable from the outgoing one.
    frame[header + 8] = b'R';
}

#[test]
fn reconstructed_ipv4_reply_swaps_endpoints_and_repairs_checksum() {
    let mut packet: [u8; 31] = [
        0x45, 0, 0, 31, 0, 0, 0x40, 0, 64, 17, 0, 0, 198, 51, 100, 1, 198, 51, 100, 2, 0xc3, 0x50,
        0xba, 0xaf, 0, 11, 0x12, 0x34, b'W', b'i', b'n',
    ];
    reply_to_probe(&mut packet);
    assert_eq!(&packet[12..20], &[198, 51, 100, 2, 198, 51, 100, 1]);
    assert_eq!(&packet[20..24], &[0xba, 0xaf, 0xc3, 0x50]);
    assert_eq!(&packet[24..], b"\0\x0b\0\0Rin");
    let sum: u32 = packet[..20]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u32::from(u16::from_be_bytes(*pair)))
        .sum();
    assert_eq!((sum >> 16) + (sum & 0xffff), 0xffff);
}

#[test]
#[ignore = "requires Wintun 0.14.1 DLL and Windows administrator privileges"]
fn real_udp_datagram_round_trips_through_native_wintun() {
    let path = std::env::var_os("WINTUN_TEST_DLL").expect("absolute path to trusted CI DLL");
    // SAFETY: CI explicitly downloads the pinned official Wintun DLL.
    let api = unsafe { Api::load(Path::new(&path)) }.unwrap();
    let name = format!("lattice-traffic-{}", std::process::id());
    let adapter = Adapter::create(api, &name, "Lattice").unwrap();
    let reactor = async_lattice::native::Reactor::new().unwrap();
    let device = WindowsDevice {
        id: adapter.snapshot().unwrap().id,
        shared: SharedSession::new(
            ManagedSession::start(adapter.clone(), 0x20_000).unwrap(),
            reactor.clone(),
        ),
    };
    let address = TestAddress::create(adapter.luid().unwrap()).unwrap();
    let index = address.ready_index();
    let socket = UdpSocket::bind(SocketAddrV4::new(LOCAL, 0)).unwrap();
    restrict_to_adapter(&socket, index).unwrap();
    socket.connect(SocketAddrV4::new(PEER, PORT)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let local_port = socket.local_addr().unwrap().port();
    let payload = format!("Wintun native UDP proof {}", std::process::id());
    assert_eq!(socket.send(payload.as_bytes()).unwrap(), payload.len());

    let cutoff = Instant::now() + Duration::from_secs(5);
    let packet = loop {
        assert!(
            Instant::now() < cutoff,
            "no matching UDP datagram in Wintun ring"
        );
        let packet = reactor
            .block_on_until(cutoff, device.recv_packet())
            .expect("wait for a packet on the test-only Wintun adapter")
            .unwrap();
        if received_udp(packet.as_ref(), local_port, payload.as_bytes()) {
            break packet;
        }
    };

    assert!(matches!(
        device.shared.set_up(false),
        Err(tunnel_lattice_core::Error::InvalidState)
    ));
    let address = packet.as_ref().as_ptr() as usize;
    let packet = std::thread::spawn(move || {
        assert_eq!(packet.as_ref().as_ptr() as usize, address);
        packet
    })
    .join()
    .unwrap();
    // Generate only the changed header and first application byte. Borrow
    // the remaining payload from the live RX slot until TX commit.
    let frame = packet.as_ref();
    let ip_len = usize::from(u16::from_be_bytes([frame[2], frame[3]]));
    let changed_len = usize::from(frame[0] & 15) * 4 + 8 + 1;
    let mut header = [0; 60 + 8 + 1];
    let changed = &mut header[..changed_len];
    changed.copy_from_slice(&frame[..changed_len]);
    reply_to_probe(changed);
    let parts: [&[u8]; 2] = [changed, &frame[changed_len..ip_len]];
    let parts = tunnel_lattice_platform::PacketParts::new(&parts).unwrap();
    assert_eq!(
        reactor
            .block_on_until(
                cutoff,
                tunnel_lattice_platform::AsyncPacketPartsSink::send_parts(&device, parts),
            )
            .unwrap()
            .unwrap(),
        ip_len
    );
    drop(packet);
    let mut returned = [0; 128];
    let len = socket
        .recv(&mut returned)
        .expect("UDP socket receives the injected Wintun reply");
    let mut expected = payload.into_bytes();
    expected[0] = b'R';
    assert_eq!(&returned[..len], expected);
    device.shared.set_up(false).unwrap();
}
