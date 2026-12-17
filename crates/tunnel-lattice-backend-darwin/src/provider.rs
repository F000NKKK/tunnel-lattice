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
                let index =
                    crate::observe::index(&name).map_err(|err| map_error(err, false, false))?;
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
    type Set = Capability;
    fn capabilities(&self) -> Capability {
        let capabilities = Capability::DEVICE_MUTATION | Capability::TAP_DEVICES;
        #[cfg(feature = "async")]
        let capabilities = capabilities | Capability::NATIVE_ASYNC;
        capabilities
    }
}

#[cfg(target_os = "macos")]
impl CapabilityProvider for DarwinDevice {
    type Set = Capability;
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

#[cfg(all(target_os = "macos", feature = "async"))]
impl tunnel_lattice_platform::AsyncPacketPartsSink for DarwinDevice {
    async fn send_parts(&self, packet: tunnel_lattice_platform::PacketParts<'_>) -> Result<usize> {
        match &self.native {
            NativeDevice::Tun(utun) => self.queue.send_parts(utun.fd(), packet).await,
            NativeDevice::Tap(tap) => tap.bpf.send_parts(&self.reactor, packet).await,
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
                Ok(
                    tunnel_lattice_model::Device::new(self.id, name, DeviceKind::Tap, mtu, admin)
                        .with_mac(tap.mac()?),
                )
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
mod tests;
