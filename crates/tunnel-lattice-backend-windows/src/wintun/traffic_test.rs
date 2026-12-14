//! Privileged Windows CI: prove that a UDP socket reaches the native Wintun
//! receive ring without any dependency on tun-rs or an external endpoint.

use super::{Adapter, Api, Session};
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

#[test]
#[ignore = "requires Wintun 0.14.1 DLL and Windows administrator privileges"]
fn real_udp_datagram_reaches_native_wintun_read_ring() {
    let path = std::env::var_os("WINTUN_TEST_DLL").expect("absolute path to trusted CI DLL");
    // SAFETY: CI explicitly downloads the pinned official Wintun DLL.
    let api = unsafe { Api::load(Path::new(&path)) }.unwrap();
    let name = format!("lattice-traffic-{}", std::process::id());
    let adapter = Adapter::create(api, &name, "Lattice").unwrap();
    let mut session = Session::start(adapter.clone(), 0x20_000).unwrap();
    let address = TestAddress::create(adapter.luid().unwrap()).unwrap();
    let index = address.ready_index();
    let socket = UdpSocket::bind(SocketAddrV4::new(LOCAL, 0)).unwrap();
    restrict_to_adapter(&socket, index).unwrap();
    let local_port = socket.local_addr().unwrap().port();
    let payload = format!("Wintun native UDP proof {}", std::process::id());
    assert_eq!(
        socket
            .send_to(payload.as_bytes(), SocketAddrV4::new(PEER, PORT))
            .unwrap(),
        payload.len()
    );

    let reactor = async_lattice::native::Reactor::new().unwrap();
    let mut frame = vec![0; u16::MAX as usize];
    let cutoff = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < cutoff,
            "no matching UDP datagram in Wintun ring"
        );
        let len = reactor
            .block_on_until(cutoff, session.recv_async(&reactor, &mut frame))
            .expect("wait for a packet on the test-only Wintun adapter")
            .unwrap();
        if received_udp(&frame[..len], local_port, payload.as_bytes()) {
            break;
        }
    }
}
