//! Native Darwin TUN and TAP provider boundary.

use std::io;

use crate::utun_frame::BufferTooSmall;
use tunnel_lattice_core::{Error, PlatformErrorCode, Result};
use tunnel_lattice_model::{
    DeviceConfig, DeviceConfigPatch, DeviceId, DeviceKind,
    backend::{ApplySteps, ApplyTarget, HostOs, apply_patch, precheck_open},
};
use tunnel_lattice_platform::backend::errno::darwin::ENXIO;

#[cfg(target_os = "macos")]
use tunnel_lattice_platform::{
    Capability, CapabilityProvider, DeviceMutator, DeviceObserver, DeviceProvider, PacketIo,
};

#[cfg(target_os = "macos")]
use crate::{tap::Tap, utun::Utun};

/// Validate without a native call. Only automatically named devices are supported.
fn check_config(config: &DeviceConfig) -> Result<()> {
    precheck_open(HostOs::Macos, config)?;
    if config.name.is_some() {
        return Err(Error::Unsupported);
    }
    // Both are optional capability requests and are ignored off Linux.
    Ok(())
}

/// Matches the existing tun-rs backend's generic error mapping. ENXIO is
/// a macOS receive/send lifecycle signal, but is not interpreted that way
/// when opening a device.
fn map_error(err: io::Error, packet_io: bool, recv: bool) -> Error {
    if packet_io && err.raw_os_error() == Some(ENXIO) {
        return Error::Disconnected;
    }
    if recv
        && err
            .get_ref()
            .is_some_and(|source| source.is::<BufferTooSmall>())
    {
        return Error::BufferTooSmall;
    }
    match err.kind() {
        io::ErrorKind::PermissionDenied => Error::PermissionDenied,
        io::ErrorKind::NotFound => Error::NotFound,
        io::ErrorKind::AlreadyExists => Error::AlreadyExists,
        io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof | io::ErrorKind::NotConnected => {
            Error::Disconnected
        }
        io::ErrorKind::Unsupported => Error::Unsupported,
        _ => Error::Platform(
            err.raw_os_error()
                .map_or(PlatformErrorCode::Unknown, PlatformErrorCode::Darwin),
        ),
    }
}

/// A vanished interface is a missing object during observation. Keep open
/// and packet-I/O error semantics separate from this classification.
fn snapshot_error(err: io::Error) -> Error {
    if err.raw_os_error() == Some(ENXIO) || err.kind() == io::ErrorKind::NotFound {
        Error::NotFound
    } else {
        map_error(err, false, false)
    }
}

/// Check the identity around the name-based ioctls and reject a detected
/// replacement. Independent reads cannot provide an atomic snapshot against
/// removal and index reuse (ABA).
fn snapshot_by_name(
    id: tunnel_lattice_model::DeviceId,
    name: String,
    mut index: impl FnMut(&str) -> io::Result<u32>,
    state: impl FnOnce(&str) -> io::Result<(u32, tunnel_lattice_model::AdminState)>,
) -> Result<tunnel_lattice_model::Device> {
    if u64::from(index(&name).map_err(snapshot_error)?) != id.value() {
        return Err(Error::NotFound);
    }
    let (mtu, admin_state) = state(&name).map_err(snapshot_error)?;
    if u64::from(index(&name).map_err(snapshot_error)?) != id.value() {
        return Err(Error::NotFound);
    }
    Ok(tunnel_lattice_model::Device::new(
        id,
        name,
        DeviceKind::Tun,
        mtu,
        admin_state,
    ))
}

/// Share exactly the model's precondition and compensation contract.
fn apply_tun(steps: &mut impl ApplySteps, id: DeviceId, patch: &DeviceConfigPatch) -> Result<()> {
    apply_patch(
        steps,
        ApplyTarget {
            id,
            kind: DeviceKind::Tun,
            mac_mutation: false,
        },
        patch,
    )
}

/// Native Darwin utun and feth/BPF provider. Opens no interface until requested.
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub struct DarwinBackend {
    #[cfg(feature = "async")]
    reactor: async_lattice::native::Reactor,
}

#[cfg(target_os = "macos")]
impl DarwinBackend {
    /// Constructs a synchronous provider without opening an interface.
    #[cfg(not(feature = "async"))]
    pub const fn new() -> Self {
        Self {}
    }

    /// Uses the application's existing native reactor without starting a worker.
    #[cfg(feature = "async")]
    pub fn with_reactor(reactor: async_lattice::native::Reactor) -> Self {
        Self { reactor }
    }

    #[cfg(test)]
    fn test_backend() -> Self {
        #[cfg(feature = "async")]
        {
            Self::with_reactor(async_lattice::native::Reactor::new().unwrap())
        }
        #[cfg(not(feature = "async"))]
        {
            Self::new()
        }
    }
}

#[cfg(all(target_os = "macos", not(feature = "async")))]
impl Default for DarwinBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "macos")]
enum NativeDevice {
    Tun(Utun),
    Tap(Tap),
}

/// An owned native interface. Dropping the last handle closes its resources.
#[cfg(target_os = "macos")]
pub struct DarwinDevice {
    native: NativeDevice,
    #[cfg(feature = "async")]
    queue: crate::utun_io::AsyncQueue,
    #[cfg(feature = "async")]
    reactor: async_lattice::native::Reactor,
    id: tunnel_lattice_model::DeviceId,
    control: std::sync::Mutex<()>,
}

#[cfg(target_os = "macos")]
impl DeviceProvider for DarwinBackend {
    type DeviceConfig = DeviceConfig;
    type Device = DarwinDevice;

    fn open(&self, config: DeviceConfig) -> Result<DarwinDevice> {
        check_config(&config)?;
        let (native, id) = match config.kind {
            DeviceKind::Tun => {
                let utun = Utun::open().map_err(|err| map_error(err, false, false))?;
                let name = utun.name().map_err(|err| map_error(err, false, false))?;
                let index = crate::observe::index(&name).map_err(|err| map_error(err, false, false))?;
                (NativeDevice::Tun(utun), DeviceId::new(u64::from(index)))
            }
            DeviceKind::Tap => {
                let mtu = config
                    .mtu
                    .map(|mtu| u16::try_from(mtu).map_err(|_| Error::InvalidState))
                    .transpose()?;
                let tap = Tap::open(mtu)?;
                if let Some(mac) = config.mac {
                    tap.set_mac(mac)?;
                }
                let id = tap.id();
                (NativeDevice::Tap(tap), id)
            }
            _ => return Err(Error::Unsupported),
        };
        let device = DarwinDevice {
            native,
            #[cfg(feature = "async")]
            queue: crate::utun_io::AsyncQueue::new(self.reactor.clone()),
            #[cfg(feature = "async")]
            reactor: self.reactor.clone(),
            id,
            control: std::sync::Mutex::new(()),
        };
        if config.kind == DeviceKind::Tun
            && let Some(mtu) = config.mtu
        {
            device.apply(DeviceConfigPatch::new(device.id, None, Some(mtu))?)?;
        }
        Ok(device)
    }
}

#[cfg(target_os = "macos")]
impl CapabilityProvider for DarwinBackend {
    fn capabilities(&self) -> Capability {
        let capabilities = Capability::DEVICE_MUTATION | Capability::TAP_DEVICES;
        #[cfg(feature = "async")]
        let capabilities = capabilities | Capability::NATIVE_ASYNC;
        capabilities
    }
}

#[cfg(target_os = "macos")]
impl CapabilityProvider for DarwinDevice {
    fn capabilities(&self) -> Capability {
        let mut capabilities = Capability::DEVICE_MUTATION;
        if matches!(&self.native, NativeDevice::Tap(_)) {
            capabilities |= Capability::MAC_MUTATION;
        }
        #[cfg(feature = "async")]
        let capabilities = capabilities | Capability::NATIVE_ASYNC;
        capabilities
    }
}

#[cfg(target_os = "macos")]
impl PacketIo for DarwinDevice {
    fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        match &self.native {
            NativeDevice::Tun(utun) => utun.recv(buf),
            NativeDevice::Tap(tap) => tap.bpf.recv_blocking(buf),
        }
        .map_err(|err| map_error(err, true, true))
    }

    fn send(&self, buf: &[u8]) -> Result<usize> {
        match &self.native {
            NativeDevice::Tun(utun) => utun.send(buf),
            NativeDevice::Tap(tap) => tap.bpf.send_blocking(buf),
        }
        .map_err(|err| map_error(err, true, false))
    }
}

#[cfg(all(target_os = "macos", feature = "async"))]
impl tunnel_lattice_platform::AsyncPacketIo for DarwinDevice {
    async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        match &self.native {
            NativeDevice::Tun(utun) => self.queue.recv(utun.fd(), buf).await,
            NativeDevice::Tap(tap) => tap.bpf.recv(&self.reactor, buf).await,
        }
        .map_err(|err| map_error(err, true, true))
    }

    async fn send(&self, packet: &[u8]) -> Result<usize> {
        match &self.native {
            NativeDevice::Tun(utun) => self.queue.send(utun.fd(), packet).await,
            NativeDevice::Tap(tap) => tap.bpf.send(&self.reactor, packet).await,
        }
        .map_err(|err| map_error(err, true, false))
    }
}

#[cfg(target_os = "macos")]
impl DeviceObserver for DarwinDevice {
    type Device = tunnel_lattice_model::Device;

    fn id(&self) -> tunnel_lattice_model::DeviceId {
        self.id
    }

    fn snapshot(&self) -> Result<Self::Device> {
        let _guard = self
            .control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &self.native {
            NativeDevice::Tun(utun) => {
                let name = utun.name().map_err(snapshot_error)?;
                snapshot_by_name(self.id, name, crate::observe::index, crate::observe::state)
            }
            NativeDevice::Tap(tap) => {
                let (name, mtu, admin) = tap.snapshot()?;
                Ok(tunnel_lattice_model::Device::new(
                    self.id,
                    name,
                    DeviceKind::Tap,
                    mtu,
                    admin,
                )
                .with_mac(tap.mac()?))
            }
        }
    }
}

#[cfg(target_os = "macos")]
struct DarwinSteps<'a>(&'a DarwinDevice);

#[cfg(target_os = "macos")]
impl DarwinSteps<'_> {
    /// Check identity immediately before a name-based operation. Darwin's
    /// ioctl API cannot make this check atomic with mutation.
    fn name(&self) -> Result<String> {
        let NativeDevice::Tun(utun) = &self.0.native else {
            return Err(Error::InvalidState);
        };
        let name = utun.name().map_err(snapshot_error)?;
        let index = crate::observe::index(&name).map_err(snapshot_error)?;
        if u64::from(index) != self.0.id.value() {
            return Err(Error::NotFound);
        }
        Ok(name)
    }
}

#[cfg(target_os = "macos")]
impl ApplySteps for DarwinSteps<'_> {
    fn mtu(&mut self) -> Result<u16> {
        let name = self.name()?;
        let (mtu, _) = crate::observe::state(&name).map_err(snapshot_error)?;
        u16::try_from(mtu).map_err(|_| Error::InvalidState)
    }

    fn set_mtu(&mut self, mtu: u16) -> Result<()> {
        let name = self.name()?;
        crate::observe::set_mtu(&name, mtu).map_err(snapshot_error)
    }

    fn mac(&mut self) -> Result<tunnel_lattice_model::MacAddress> {
        Err(Error::Unsupported)
    }

    fn set_mac(&mut self, _mac: tunnel_lattice_model::MacAddress) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn set_up(&mut self, up: bool) -> Result<()> {
        let name = self.name()?;
        crate::observe::set_up(&name, up).map_err(snapshot_error)
    }
}

#[cfg(target_os = "macos")]
impl DeviceMutator for DarwinDevice {
    type DeviceConfigPatch = DeviceConfigPatch;

    fn apply(&self, patch: Self::DeviceConfigPatch) -> Result<()> {
        let _guard = self
            .control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &self.native {
            NativeDevice::Tun(_) => apply_tun(&mut DarwinSteps(self), self.id, &patch),
            NativeDevice::Tap(tap) => apply_patch(
                &mut TapSteps(tap),
                ApplyTarget {
                    id: self.id,
                    kind: DeviceKind::Tap,
                    mac_mutation: true,
                },
                &patch,
            ),
        }
    }
}

#[cfg(target_os = "macos")]
struct TapSteps<'a>(&'a Tap);

#[cfg(target_os = "macos")]
impl ApplySteps for TapSteps<'_> {
    fn mtu(&mut self) -> Result<u16> {
        let (_, mtu, _) = self.0.snapshot()?;
        u16::try_from(mtu).map_err(|_| Error::InvalidState)
    }

    fn set_mtu(&mut self, mtu: u16) -> Result<()> {
        self.0.set_mtu(mtu)
    }

    fn mac(&mut self) -> Result<tunnel_lattice_model::MacAddress> {
        self.0.mac()
    }

    fn set_mac(&mut self, mac: tunnel_lattice_model::MacAddress) -> Result<()> {
        self.0.set_mac(mac)
    }

    fn set_up(&mut self, up: bool) -> Result<()> {
        self.0.set_up(up)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeSteps {
        calls: Vec<String>,
        fail_up: bool,
    }

    impl ApplySteps for FakeSteps {
        fn mtu(&mut self) -> Result<u16> {
            self.calls.push("read_mtu".into());
            Ok(1500)
        }
        fn set_mtu(&mut self, mtu: u16) -> Result<()> {
            self.calls.push(format!("mtu={mtu}"));
            Ok(())
        }
        fn mac(&mut self) -> Result<tunnel_lattice_model::MacAddress> {
            panic!("TUN must not read MAC")
        }
        fn set_mac(&mut self, _: tunnel_lattice_model::MacAddress) -> Result<()> {
            panic!("TUN must not write MAC")
        }
        fn set_up(&mut self, up: bool) -> Result<()> {
            self.calls.push(format!("up={up}"));
            if self.fail_up {
                Err(Error::PermissionDenied)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn mutation_rejects_invalid_patches_before_any_native_step() {
        use tunnel_lattice_model::{DesiredAdminState, MacAddress};
        let id = DeviceId::new(7);
        let mut steps = FakeSteps::default();
        let wrong_id =
            DeviceConfigPatch::new(DeviceId::new(8), Some(DesiredAdminState::Up), None).unwrap();
        assert!(matches!(
            apply_tun(&mut steps, id, &wrong_id),
            Err(Error::InvalidState)
        ));
        let big_mtu = DeviceConfigPatch::new(id, None, Some(65536)).unwrap();
        assert!(matches!(
            apply_tun(&mut steps, id, &big_mtu),
            Err(Error::InvalidState)
        ));
        let mac = DeviceConfigPatch::new_mac(id, MacAddress::new([2, 0, 0, 0, 0, 1]));
        assert!(matches!(
            apply_tun(&mut steps, id, &mac),
            Err(Error::InvalidState)
        ));
        assert!(steps.calls.is_empty());
    }

    #[test]
    fn failed_admin_change_compensates_mtu_and_returns_original_error() {
        use tunnel_lattice_model::DesiredAdminState;
        let id = DeviceId::new(7);
        let mut steps = FakeSteps {
            fail_up: true,
            ..Default::default()
        };
        let patch = DeviceConfigPatch::new(id, Some(DesiredAdminState::Up), Some(1400)).unwrap();
        assert!(matches!(
            apply_tun(&mut steps, id, &patch),
            Err(Error::PermissionDenied)
        ));
        assert_eq!(steps.calls, ["read_mtu", "mtu=1400", "up=true", "mtu=1500"]);
    }

    #[test]
    fn snapshot_enxio_is_not_found_but_open_preserves_platform_error() {
        assert!(matches!(
            snapshot_error(io::Error::from_raw_os_error(ENXIO)),
            Error::NotFound
        ));
        assert!(matches!(
            map_error(io::Error::from_raw_os_error(ENXIO), false, false),
            Error::Platform(PlatformErrorCode::Darwin(ENXIO))
        ));
        assert!(matches!(
            snapshot_error(io::ErrorKind::PermissionDenied.into()),
            Error::PermissionDenied
        ));
    }

    #[test]
    fn snapshot_checks_identity_before_and_after_reading_state() {
        use tunnel_lattice_model::{AdminState, DeviceId};
        let id = DeviceId::new(7);
        let snapshot = snapshot_by_name(
            id,
            "utun7".into(),
            |_| Ok(7),
            |_| Ok((1500, AdminState::Up)),
        )
        .unwrap();
        assert_eq!((snapshot.id, snapshot.mtu), (id, 1500));
        assert!(matches!(
            snapshot_by_name(
                id,
                "utun7".into(),
                |_| Ok(8),
                |_| panic!("must not read another interface")
            ),
            Err(Error::NotFound)
        ));
        let mut indexes = [7, 8].into_iter();
        assert!(matches!(
            snapshot_by_name(
                id,
                "utun7".into(),
                |_| Ok(indexes.next().unwrap()),
                |_| Ok((1500, AdminState::Up))
            ),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            snapshot_by_name(
                id,
                "utun7".into(),
                |_| Ok(7),
                |_| Err(io::Error::from_raw_os_error(ENXIO))
            ),
            Err(Error::NotFound)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "opens a real utun interface and requires macOS privileges"]
    fn opened_tun_has_a_stable_identity_and_observable_snapshot() {
        let device = DarwinBackend::test_backend()
            .open(DeviceConfig::new(DeviceKind::Tun))
            .unwrap();
        let id = device.id();
        let first = device.snapshot().unwrap();
        let second = device.snapshot().unwrap();
        assert_eq!(first.id, id);
        assert_eq!(second.id, id);
        assert_eq!(first.kind, DeviceKind::Tun);
        assert_eq!(second.kind, DeviceKind::Tun);
        assert!(first.name.starts_with("utun"));
        assert!(first.mtu > 0);
        assert!(first.mac.is_none());
        assert!(device.capabilities().contains(Capability::DEVICE_MUTATION));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "opens and mutates a real utun interface and requires macOS privileges"]
    fn real_tun_mtu_and_admin_patches_are_observable() {
        use tunnel_lattice_model::{AdminState, DesiredAdminState};
        let device = DarwinBackend::test_backend()
            .open(DeviceConfig::new(DeviceKind::Tun))
            .unwrap();
        let id = device.id();
        device
            .apply(DeviceConfigPatch::new(id, None, Some(1300)).unwrap())
            .unwrap();
        assert_eq!(device.snapshot().unwrap().mtu, 1300);
        device
            .apply(DeviceConfigPatch::new(id, Some(DesiredAdminState::Up), None).unwrap())
            .unwrap();
        assert_eq!(device.snapshot().unwrap().admin_state, AdminState::Up);
        device
            .apply(DeviceConfigPatch::new(id, Some(DesiredAdminState::Down), None).unwrap())
            .unwrap();
        assert_eq!(device.snapshot().unwrap().admin_state, AdminState::Down);
    }

    #[cfg(all(target_os = "macos", feature = "async"))]
    #[test]
    #[ignore = "opens an unconfigured real utun interface and requires macOS privileges"]
    fn real_utun_async_read_can_be_cancelled_and_rearmed() {
        use std::{
            future::Future,
            os::fd::AsRawFd,
            task::{Context, Poll, Waker},
            time::{Duration, Instant},
        };
        use tunnel_lattice_platform::AsyncPacketIo;

        let backend = DarwinBackend::test_backend();
        let device = backend.open(DeviceConfig::new(DeviceKind::Tun)).unwrap();
        let before = device.snapshot().unwrap();
        assert!(device.capabilities().contains(Capability::NATIVE_ASYNC));
        let NativeDevice::Tun(utun) = &device.native else {
            panic!("expected utun");
        };
        let flags = || {
            // SAFETY: F_GETFL only observes the live descriptor owned by device.
            let flags = unsafe { libc::fcntl(utun.fd().as_raw_fd(), libc::F_GETFL) };
            assert!(flags >= 0);
            flags
        };
        let original_flags = flags();
        assert_eq!(original_flags & libc::O_NONBLOCK, 0);
        let mut packet = [0; 2048];

        // The freshly opened interface has no configured address or route.
        // Expiring the read drops its temporary registration without closing
        // the owner, and a second independent read must wait as well.
        for _ in 0..2 {
            let error = {
                let mut receive = std::pin::pin!(AsyncPacketIo::recv(&device, &mut packet));
                assert!(matches!(
                    receive
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop())),
                    Poll::Pending
                ));
                backend
                    .reactor
                    .block_on_until(Instant::now() + Duration::from_millis(100), receive)
                    .expect_err("an unconfigured utun must not complete an empty read")
            };
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert_eq!(flags(), original_flags);
            let current = device.snapshot().unwrap();
            assert_eq!((current.id, &current.name), (before.id, &before.name));
        }
    }

    #[cfg(all(target_os = "macos", feature = "async"))]
    #[test]
    #[ignore = "configures a disposable utun and requires macOS administrator privileges"]
    fn real_utun_async_round_trips_kernel_udp() {
        use std::{
            ffi::CString,
            net::{Ipv4Addr, UdpSocket},
            os::fd::AsRawFd,
            process::Command,
            time::{Duration, Instant},
        };
        use tunnel_lattice_platform::AsyncPacketIo;

        let backend = DarwinBackend::test_backend();
        let device = backend.open(DeviceConfig::new(DeviceKind::Tun)).unwrap();
        let NativeDevice::Tun(utun) = &device.native else {
            panic!("expected utun");
        };
        let name = utun.name().unwrap();
        // This address pair belongs only to the point-to-point interface
        // owned by device; dropping it also discards its connected route.
        let local = Ipv4Addr::new(198, 51, 100, 1);
        let remote = Ipv4Addr::new(198, 51, 100, 2);
        let configured = Command::new("/sbin/ifconfig")
            .args([
                &name,
                "inet",
                &local.to_string(),
                &remote.to_string(),
                "netmask",
                "255.255.255.255",
                "up",
            ])
            .output()
            .unwrap();
        assert!(
            configured.status.success(),
            "configure disposable utun: {}",
            String::from_utf8_lossy(&configured.stderr)
        );

        let name = CString::new(name).unwrap();
        // SAFETY: name points to a live, NUL-terminated interface name.
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        assert_ne!(index, 0);
        let socket = UdpSocket::bind((local, 0)).unwrap();
        // SAFETY: socket owns an open IPv4 UDP descriptor. IP_BOUND_IF
        // takes a pointer to a host-order unsigned interface index.
        let bound = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_BOUND_IF,
                (&raw const index).cast(),
                std::mem::size_of_val(&index) as libc::socklen_t,
            )
        };
        if bound != 0 {
            panic!(
                "bind UDP traffic to disposable utun: {}",
                io::Error::last_os_error()
            );
        }

        let source_port = socket.local_addr().unwrap().port();
        let destination_port = 39091_u16;
        let payload = b"lattice-native-utun";
        let reply_payload = b"Lattice-native-utun";
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        assert_eq!(
            socket.send_to(payload, (remote, destination_port)).unwrap(),
            payload.len()
        );
        backend
            .reactor
            .block_on_until(Instant::now() + Duration::from_secs(3), async {
                let mut packet = [0; 2048];
                // Ignore link setup traffic, but never accept another flow.
                for _ in 0..32 {
                    let len = AsyncPacketIo::recv(&device, &mut packet).await.unwrap();
                    let packet = &mut packet[..len];
                    if packet.len() < 28
                        || packet[0] >> 4 != 4
                        || packet[9] != 17
                        || packet[12..16] != local.octets()
                        || packet[16..20] != remote.octets()
                    {
                        continue;
                    }
                    let ip_header_len = usize::from(packet[0] & 15) * 4;
                    assert!(ip_header_len >= 20);
                    assert_eq!(usize::from(u16::from_be_bytes([packet[2], packet[3]])), len);
                    let (ip, udp) = packet.split_at_mut(ip_header_len);
                    assert!(udp.len() >= 8);
                    if u16::from_be_bytes([udp[0], udp[1]]) != source_port
                        || u16::from_be_bytes([udp[2], udp[3]]) != destination_port
                    {
                        continue;
                    }
                    assert_eq!(usize::from(u16::from_be_bytes([udp[4], udp[5]])), udp.len());
                    assert_eq!(&udp[8..], payload);

                    // Inject the matching peer response on this same device.
                    // A zero UDP checksum is valid for this IPv4 test; the
                    // IPv4 header checksum itself must be recomputed.
                    ip[12..16].copy_from_slice(&remote.octets());
                    ip[16..20].copy_from_slice(&local.octets());
                    ip[10..12].fill(0);
                    let checksum = ipv4_checksum(ip);
                    ip[10..12].copy_from_slice(&checksum.to_be_bytes());
                    udp[0..2].copy_from_slice(&destination_port.to_be_bytes());
                    udp[2..4].copy_from_slice(&source_port.to_be_bytes());
                    udp[6..8].fill(0);
                    udp[8..].copy_from_slice(reply_payload);
                    assert_eq!(AsyncPacketIo::send(&device, packet).await.unwrap(), len);
                    return;
                }
                panic!("disposable utun did not receive the expected kernel UDP packet");
            })
            .unwrap();
        let mut reply = [0; 128];
        let (len, peer) = socket.recv_from(&mut reply).unwrap();
        assert_eq!(peer, (remote, destination_port).into());
        assert_eq!(&reply[..len], reply_payload);
    }

    fn ipv4_checksum(header: &[u8]) -> u16 {
        let (words, remainder) = header.as_chunks::<2>();
        assert!(remainder.is_empty());
        let mut sum = words
            .iter()
            .map(|&word| u32::from(u16::from_be_bytes(word)))
            .sum::<u32>();
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    #[test]
    fn test_ipv4_reply_checksum_matches_reference_header() {
        let mut header = [
            0x45, 0, 0, 28, 0x12, 0x34, 0, 0, 64, 17, 0, 0, 198, 51, 100, 2, 198, 51, 100, 1,
        ];
        assert_eq!(ipv4_checksum(&header), 0x1433);
        header[10..12].copy_from_slice(&[0x14, 0x33]);
        assert_eq!(ipv4_checksum(&header), 0);
    }

    #[test]
    fn unsupported_and_invalid_requests_fail_before_native_calls() {
        assert!(check_config(&DeviceConfig::new(DeviceKind::Tun)).is_ok());
        assert!(check_config(&DeviceConfig::new(DeviceKind::Tap)).is_ok());
        assert!(matches!(
            check_config(&DeviceConfig::new(DeviceKind::Tap).with_name("feth1")),
            Err(Error::Unsupported)
        ));
        assert!(matches!(
            check_config(&DeviceConfig::new(DeviceKind::Tun).with_name("utun1")),
            Err(Error::Unsupported)
        ));
        assert!(matches!(
            check_config(&DeviceConfig::new(DeviceKind::Tun).with_name("wrong")),
            Err(Error::InvalidState)
        ));
        assert!(check_config(&DeviceConfig::new(DeviceKind::Tun).with_mtu(1500)).is_ok());
        assert!(matches!(
            check_config(&DeviceConfig::new(DeviceKind::Tun).with_mtu(65536)),
            Err(Error::InvalidState)
        ));
        assert!(
            check_config(
                &DeviceConfig::new(DeviceKind::Tun)
                    .with_offload(true)
                    .with_multi_queue(true)
            )
            .is_ok()
        );
    }

    #[test]
    fn receive_overflow_is_distinct_from_native_invalid_input_and_send() {
        let overflow = || io::Error::new(io::ErrorKind::InvalidData, BufferTooSmall);
        assert!(matches!(
            map_error(overflow(), true, true),
            Error::BufferTooSmall
        ));
        assert!(matches!(
            map_error(overflow(), true, false),
            Error::Platform(PlatformErrorCode::Unknown)
        ));
        assert!(matches!(
            map_error(io::ErrorKind::InvalidInput.into(), true, true),
            Error::Platform(PlatformErrorCode::Unknown)
        ));
        assert!(matches!(
            map_error(io::ErrorKind::InvalidData.into(), true, true),
            Error::Platform(PlatformErrorCode::Unknown)
        ));
        assert!(matches!(
            map_error(io::Error::from_raw_os_error(22), true, true),
            Error::Platform(PlatformErrorCode::Darwin(22))
        ));
    }

    #[test]
    fn native_and_lifecycle_errors_are_classified_without_losing_codes() {
        assert!(matches!(
            map_error(io::ErrorKind::PermissionDenied.into(), false, false),
            Error::PermissionDenied
        ));
        assert!(matches!(
            map_error(io::ErrorKind::UnexpectedEof.into(), true, true),
            Error::Disconnected
        ));
        assert!(matches!(
            map_error(io::Error::from_raw_os_error(ENXIO), true, false),
            Error::Disconnected
        ));
        assert!(matches!(
            map_error(io::Error::from_raw_os_error(ENXIO), false, false),
            Error::Platform(PlatformErrorCode::Darwin(ENXIO))
        ));
    }
}
