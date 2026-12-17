//! Cross-platform Rust library for native TUN/TAP tunnel interfaces.
//!
//! Select the native provider with `linux`, `macos` or `windows`.
//! Linux and macOS use `Tunnel::with_reactor` with the application's
//! Async Lattice reactor. On Windows, use `WindowsBackend::with_reactor`
//! with a trusted Wintun DLL, then `Tunnel::new`. The library opens no
//! device and starts no runtime implicitly.
//!
//! The facade can also wrap a caller-supplied backend with `Tunnel::new`.
//! IP addresses and routes are administered separately by Net Lattice.

#![warn(missing_docs)]

#[cfg(feature = "ethernet")]
pub use link_lattice_ethernet::EthernetFrame;
#[cfg(feature = "ethernet")]
pub use packet_source::EthernetReceiveError;
#[cfg(feature = "async")]
pub use tunnel_lattice_async::{
    MateriaPacket, MateriaPool, PacketBuf, PacketPool, PacketStream, PooledPacketSource,
    send_framed_packet,
};
#[cfg(feature = "async")]
mod packet_source;
#[cfg(all(feature = "macos", target_os = "macos"))]
pub use tunnel_lattice_backend_darwin::{DarwinBackend, DarwinDevice};
#[cfg(all(feature = "linux", target_os = "linux"))]
pub use tunnel_lattice_backend_linux::{LinuxBackend, LinuxDevice};
#[cfg(all(feature = "windows", target_os = "windows"))]
pub use tunnel_lattice_backend_windows::{WindowsBackend, WindowsDevice, WindowsPacket};
pub use tunnel_lattice_core::{Error, PlatformErrorCode, Result};
pub use tunnel_lattice_model::{
    AdminState, DesiredAdminState, Device, DeviceConfig, DeviceConfigPatch, DeviceId, DeviceKind,
    MacAddress,
};
#[cfg(feature = "async")]
pub use tunnel_lattice_platform::{
    AsyncPacketIo, AsyncPacketPartsSink, AsyncPacketSink, AsyncPacketSource, MAX_PACKET_PARTS,
    PacketParts,
};
pub use tunnel_lattice_platform::{
    Capability, CapabilityProvider, DeviceMutator, DeviceObserver, DeviceProvider,
    MultiQueueProvider, PacketIo, PersistentDevice,
};

/// An open device handle bound to this facade's concrete model types.
///
/// A single named bound for what `Tunnel::open` accepts and `Handle` wraps,
/// instead of repeating the same four-trait list on both `impl` blocks —
/// blanket-implemented for every type that satisfies it, so no backend ever
/// implements this trait by name.
pub trait ConnectedDevice:
    PacketIo
    + DeviceObserver<Device = Device>
    + DeviceMutator<DeviceConfigPatch = DeviceConfigPatch>
    + CapabilityProvider<Set = Capability>
{
}

impl<T> ConnectedDevice for T where
    T: PacketIo
        + DeviceObserver<Device = Device>
        + DeviceMutator<DeviceConfigPatch = DeviceConfigPatch>
        + CapabilityProvider<Set = Capability>
{
}

/// A connected backend for creating and operating TUN/TAP devices.
///
/// Generic over the backend the same way `net_lattice::Lattice<Backend>`
/// is: `tunnel_lattice_platform::DeviceProvider`'s associated types are
/// bound to the concrete `tunnel_lattice_model` types here, at the facade
/// layer, not inside `tunnel-lattice-platform` itself.
pub struct Tunnel<B> {
    backend: B,
}

impl<B> Tunnel<B> {
    /// Wraps any backend, for example one implemented outside this
    /// workspace or a test double.
    ///
    /// `open` is available once the backend implements [`DeviceProvider`]
    /// with this crate's [`DeviceConfig`] and a device type satisfying
    /// [`ConnectedDevice`]; other methods need only their own bound:
    ///
    /// ```
    /// use tunnel_lattice::{Capability, CapabilityProvider, Tunnel};
    ///
    /// /// A backend that reports no capabilities.
    /// struct Minimal;
    ///
    /// impl CapabilityProvider for Minimal {
    ///     type Set = Capability;
    ///     fn capabilities(&self) -> Capability {
    ///         Capability::empty()
    ///     }
    /// }
    ///
    /// let tunnel = Tunnel::new(Minimal);
    /// assert!(tunnel.capabilities().is_empty());
    /// ```
    pub const fn new(backend: B) -> Self {
        Self { backend }
    }
}

impl<B> Tunnel<B>
where
    B: CapabilityProvider<Set = Capability>,
{
    /// Returns the capabilities the backend reports for this host before
    /// any device is opened.
    ///
    /// A capability that depends on the host (for example a driver that
    /// may not be installed) is reported only if the backend detected it.
    /// `open` stays authoritative: it is never refused in advance because
    /// of this answer. A [`Handle`]'s own [`Handle::capabilities`] can add
    /// flags that depend on the opened device.
    pub fn capabilities(&self) -> Capability {
        self.backend.capabilities()
    }
}

impl<B> Tunnel<B>
where
    B: DeviceProvider<DeviceConfig = DeviceConfig>,
    B::Device: ConnectedDevice,
{
    /// Opens a new device matching `config`.
    pub fn open(&self, config: DeviceConfig) -> Result<Handle<B::Device>> {
        let kind = config.kind;
        Ok(Handle {
            device: std::sync::Arc::new(self.backend.open(config)?),
            kind,
        })
    }
}

#[cfg(all(feature = "linux", target_os = "linux"))]
impl Tunnel<LinuxBackend> {
    /// Selects native Linux TUN/TAP using the application's reactor.
    ///
    /// The reactor must be driven by the caller. Creating this provider
    /// starts no worker and opens no device. Opening and configuring a
    /// TUN/TAP device remains an explicit, synchronous privileged operation.
    pub fn with_reactor(reactor: tunnel_lattice_backend_linux::Reactor) -> Self {
        Self::new(LinuxBackend::with_reactor(reactor))
    }
}

#[cfg(all(feature = "macos", target_os = "macos"))]
impl Tunnel<DarwinBackend> {
    /// Selects native macOS utun and feth/BPF using the application's reactor.
    ///
    /// Only automatically named TUN and TAP interfaces are supported.
    /// No background worker is started.
    pub fn with_reactor(reactor: tunnel_lattice_backend_darwin::Reactor) -> Self {
        Self::new(DarwinBackend::with_reactor(reactor))
    }
}

/// An open TUN/TAP device.
///
/// ## Ownership and concurrency contract
///
/// `Handle<D>` wraps the backend's device handle in an `Arc<D>` — there is
/// no single owner in the usual sense; the underlying device stays open for
/// as long as *any* clone of the `Arc` is alive, and `Handle` is [`Clone`]
/// specifically to make that sharing explicit and deliberate rather than an
/// implementation detail only `packet_stream` uses internally.
///
/// Cloning shares one native queue. On a device that implements
/// [`MultiQueueProvider`], an additional queue has its own independent handle.
/// An async packet stream keeps a shared reference to its device. Send futures
/// borrow their input buffer rather than retaining or copying it.
pub struct Handle<D> {
    device: std::sync::Arc<D>,
    kind: DeviceKind,
}

impl<D> Clone for Handle<D> {
    /// Cheap: clones the underlying `Arc<D>`, not the device itself — see
    /// the type's docs on what sharing a clone means for concurrent access
    /// and `Drop`.
    fn clone(&self) -> Self {
        Handle {
            device: std::sync::Arc::clone(&self.device),
            kind: self.kind,
        }
    }
}

impl<D> Handle<D>
where
    D: ConnectedDevice,
{
    /// Returns this handle's device identity, captured when the device was
    /// opened. Makes no native call.
    ///
    /// Equal to `snapshot()?.id`. It is not guaranteed to equal the
    /// interface's current OS index (see [`DeviceId`]); to find the same
    /// interface through `net-lattice`, resolve it by `snapshot()?.name`.
    ///
    /// There is deliberately no `name()` shortcut: an interface can be
    /// renamed outside this process, so read the current name with
    /// `snapshot()?.name`.
    pub fn id(&self) -> DeviceId {
        self.device.id()
    }

    /// Returns whether this device is TUN or TAP, as requested at open.
    /// Makes no native call.
    pub fn kind(&self) -> DeviceKind {
        self.kind
    }

    /// Reads one packet into `buf`, returning the number of bytes written.
    ///
    /// Blocks the calling thread until a packet arrives. Inside async code,
    /// receive with `packet_stream` instead.
    ///
    pub fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        self.device.recv(buf)
    }

    /// Reads up to `min(bufs.len(), lens.len())` packets, one per element,
    /// returning how many were received.
    ///
    /// Passes straight through to the device's [`PacketIo::recv_batch`],
    /// with its prefix contract: `Ok(n)` means packets were written to
    /// `bufs[..n]` in device order, with `lens[i]` the length of packet
    /// `i`, each framed as [`Handle::recv`] frames it. Only
    /// `bufs[i][..lens[i]]` for `i < n` is meaningful; the device may have
    /// written anywhere in every buffer. An empty `bufs` or `lens` returns
    /// `Ok(0)` without a native call.
    ///
    /// The call blocks only until the first packet arrives, then takes
    /// whatever further packets the device has ready without blocking
    /// again, so `n` may be anything from 1 to the capacity. How many
    /// packets one call returns is up to the backend: the default takes
    /// exactly one.
    ///
    /// ```no_run
    /// # use tunnel_lattice::{ConnectedDevice, Handle, Result};
    /// # fn example<D: ConnectedDevice>(device: &Handle<D>) -> Result<()> {
    /// let mut storage = vec![[0u8; 1500]; 32];
    /// let mut bufs: Vec<&mut [u8]> = storage.iter_mut().map(|buf| &mut buf[..]).collect();
    /// let mut lens = [0usize; 32];
    /// let received = device.recv_batch(&mut bufs, &mut lens)?;
    /// for (buf, &len) in bufs.iter().zip(&lens).take(received) {
    ///     println!("{len} bytes: {:?}", &buf[..len]);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Blocks the calling thread like [`Handle::recv`], with the same
    /// runtime requirements; inside async code use `recv_batch_async`
    /// instead.
    ///
    /// # Errors
    ///
    /// The error that kept the first packet from being received, classified
    /// as [`Handle::recv`] classifies it; nothing was received. A failure
    /// after some packets were received is reported as `Ok(k)` instead, and
    /// appears on the next call. A packet too large for `bufs[0]` is
    /// discarded as [`Error::BufferTooSmall`]; one too large for a later
    /// buffer ends the batch, and either it is received by the next call or
    /// the next call returns `Error::BufferTooSmall` for it.
    ///
    /// # Panics
    ///
    /// Under the same conditions as [`Handle::recv`].
    pub fn recv_batch(&self, bufs: &mut [&mut [u8]], lens: &mut [usize]) -> Result<usize> {
        self.device.recv_batch(bufs, lens)
    }

    /// Writes one packet from `buf`.
    ///
    /// Blocks the calling thread until the packet is written. Inside async
    /// code, use `send_async` instead.
    ///
    pub fn send(&self, buf: &[u8]) -> Result<usize> {
        self.device.send(buf)
    }

    /// Writes a prefix of `packets`, in order, returning how many were sent.
    ///
    /// Each element is one packet, framed as for [`Handle::send`]. Passes
    /// straight through to the device's [`PacketIo::send_batch`], with its
    /// prefix contract: `Ok(n)` means `packets[..n]` were each sent whole
    /// and in order and the rest were not touched, and `n` may be less than
    /// `packets.len()`; `Err` means nothing was sent. A failure after some
    /// packets were sent is reported as `Ok(k)`, and the error appears on
    /// the next call, starting at `packets[k]`. An empty slice returns
    /// `Ok(0)`.
    ///
    /// To send every packet, loop:
    ///
    /// ```no_run
    /// # use tunnel_lattice::{ConnectedDevice, Handle, Result};
    /// # fn example<D: ConnectedDevice>(device: &Handle<D>, packets: &[&[u8]]) -> Result<()> {
    /// let mut rest = packets;
    /// while !rest.is_empty() {
    ///     let sent = device.send_batch(rest)?;
    ///     rest = &rest[sent..];
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Blocks the calling thread like [`Handle::send`], with the same
    /// runtime requirements; inside async code use `send_batch_async`
    /// instead.
    ///
    /// # Errors
    ///
    /// The error of the first packet, classified as [`Handle::send`]
    /// classifies it.
    ///
    /// # Panics
    ///
    /// Under the same conditions as [`Handle::send`].
    pub fn send_batch(&self, packets: &[&[u8]]) -> Result<usize> {
        self.device.send_batch(packets)
    }

    /// Returns this device's current observed state.
    pub fn snapshot(&self) -> Result<Device> {
        self.device.snapshot()
    }

    /// Applies an MTU or administrative-state patch to this device.
    pub fn apply(&self, patch: DeviceConfigPatch) -> Result<()> {
        self.device.apply(patch)
    }

    /// Returns the runtime-dependent capabilities this device has available.
    pub fn capabilities(&self) -> Capability {
        self.device.capabilities()
    }
}

/// Persistence, available only when the device type implements
/// [`PersistentDevice`].
///
/// The native Linux device implements this trait.
impl<D> Handle<D>
where
    D: PersistentDevice,
{
    /// Marks this device persistent, so it survives its last handle closing
    /// (including this process exiting) — see [`PersistentDevice`]'s docs.
    /// A later process re-attaches by opening the same name, kind, and
    /// multi-queue setting. Requires `Capability::PERSISTENT_DEVICES`; only
    /// the native Linux device implements this today, and on other targets
    /// the method does not exist (a compile error, not
    /// `Error::Unsupported`).
    pub fn persist(&self) -> Result<()> {
        self.device.persist()
    }

    /// Clears persistence, so the device is destroyed when its last handle
    /// (in any process) closes — see [`PersistentDevice`]'s docs.
    /// Idempotent, and works from any handle or queue attached to the
    /// device, including one re-attached by name in another process.
    /// Requires `Capability::PERSISTENT_DEVICES`; only the native Linux device implements this today, and on other targets the method does
    /// not exist (a compile error, not `Error::Unsupported`).
    pub fn unpersist(&self) -> Result<()> {
        self.device.unpersist()
    }
}

/// Multi-queue, available only when the device type implements
/// [`MultiQueueProvider`].
///
/// The native Linux device implements this trait. Sharing one device queue
/// across threads does not require multi-queue support.
impl<D> Handle<D>
where
    D: MultiQueueProvider,
{
    /// Duplicates this device's hardware-scheduled queue for use from
    /// another thread — see [`MultiQueueProvider`]'s docs. Requires
    /// `Capability::MULTI_QUEUE` and that the device was opened with
    /// `DeviceConfig::with_multi_queue(true)` (otherwise
    /// `Error::Unsupported`); only the native Linux device implements this
    /// today, and on other targets the method does not exist (a compile
    /// error).
    pub fn additional_queue(&self) -> Result<Handle<D>> {
        Ok(Handle {
            device: std::sync::Arc::new(self.device.additional_queue()?),
            kind: self.kind,
        })
    }
}

#[cfg(feature = "async")]
impl<D> Handle<D>
where
    D: PacketIo + AsyncPacketIo + CapabilityProvider<Set = Capability> + Send + Sync + 'static,
{
    /// Returns a `futures::Stream` of received packets.
    ///
    /// Each `Ok` item is a [`PacketBuf`] holding exactly one packet as
    /// [`PacketIo::recv`] frames it (one raw IP packet for TUN, one Ethernet
    /// frame for TAP), received straight into a slot of a [`PacketPool`]
    /// built with `PacketPool::with_buf_len(buf_len)`. Dropping the item
    /// returns its slot; while the consumer holds every slot, the stream
    /// waits instead of receiving. Use `to_vec()` for an owned copy.
    ///
    /// `buf_len` is the per-packet receive buffer size; use
    /// `self.snapshot()?.recv_buffer_len()` ([`Device::recv_buffer_len`]),
    /// which fits one packet at the device's current MTU, Ethernet framing
    /// included for TAP. A packet larger than `buf_len` is never truncated:
    /// it is discarded, the stream yields `Err(Error::BufferTooSmall)`, and
    /// it keeps receiving.
    ///
    /// Every other error is yielded once and then the stream ends: both
    /// `Err(Error::Disconnected)` (the device is gone for good) and errors
    /// the device can recover from, such as `Err(Error::InvalidState)`
    /// after the interface was administratively disabled. To keep
    /// receiving after recovering (for example after applying
    /// `DesiredAdminState::Up`), call `packet_stream` again for a new
    /// stream.
    ///
    /// The stream adapter never yields `InvalidState` for its own reasons;
    /// a rejected `buf_len` is reported only by this method's own `Err`.
    /// # Panics
    ///
    /// On the thread-bridge branch (a device without
    /// `Capability::NATIVE_ASYNC`), if the OS cannot spawn the worker thread.
    ///
    /// # Aborts
    ///
    /// If the pool's slab allocation fails, as [`PacketPool::new`] does.
    pub fn packet_stream(&self, buf_len: usize) -> Result<tunnel_lattice_async::PacketStream> {
        Ok(self.packet_stream_with_pool(PacketPool::with_buf_len(buf_len)?))
    }

    /// Like `packet_stream`, but receives into `pool`, which may be shared
    /// with other streams. Every item's length is at most `pool.buf_len()`.
    ///
    /// Streams that share a pool share its slots: a consumer that holds
    /// many items can starve the other streams on the same pool.
    ///
    /// # Panics
    ///
    /// On the thread-bridge branch (a device without
    /// `Capability::NATIVE_ASYNC`), if the OS cannot spawn the worker thread.
    pub fn packet_stream_with_pool(&self, pool: PacketPool) -> tunnel_lattice_async::PacketStream {
        let device = std::sync::Arc::clone(&self.device);
        if self
            .device
            .capabilities()
            .contains(Capability::NATIVE_ASYNC)
        {
            tunnel_lattice_async::from_async_device_with_pool(device, pool)
        } else {
            tunnel_lattice_async::from_device_with_pool(device, pool)
        }
    }
}

#[cfg(feature = "async")]
impl<D> Handle<D>
where
    D: AsyncPacketIo,
{
    /// Writes one packet from `buf` without blocking the calling thread.
    ///
    /// The async counterpart of [`Handle::send`]: `buf` holds exactly one
    /// packet, framed as [`PacketIo::send`] expects (one raw IP packet for
    /// TUN, one Ethernet frame for TAP). The returned future is the device's
    /// own [`AsyncPacketIo::send`] future, unchanged: this method adds no
    /// validation, mapping, allocation, or copy. A received [`PacketBuf`]
    /// derefs to `[u8]`, so it can be passed straight through.
    ///
    /// Use this rather than the blocking `send` inside async code.
    /// Errors and cancellation follow the selected backend's
    /// [`AsyncPacketIo::send`] contract.
    pub fn send_async(&self, buf: &[u8]) -> impl Future<Output = Result<usize>> + Send {
        AsyncPacketIo::send(&*self.device, buf)
    }

    /// Writes a prefix of `packets`, in order, without blocking the calling
    /// thread, returning how many were sent.
    ///
    /// The async counterpart of [`Handle::send_batch`], with the same prefix
    /// contract: `Ok(n)` means `packets[..n]` were each sent whole and in
    /// order (`n` may be less than `packets.len()`, so callers loop), and
    /// `Err` means nothing was sent. The returned future is the device's own
    /// [`AsyncPacketIo::send_batch`] future, unchanged, and must be polled
    /// as `send_async`'s is. Like `send_async`, there is no capability
    /// check and no fallback.
    ///
    /// # Errors
    ///
    /// The error of the first packet, classified as `send_async` classifies
    /// it.
    ///
    /// # Cancellation
    ///
    /// Dropping the future before it completes is always safe and leaves an
    /// unknown prefix of `packets` sent: each packet whole and at most once,
    /// and never a packet after one that was not sent. A caller that must
    /// know how many packets went out has to await the future to
    /// completion.
    pub fn send_batch_async(&self, packets: &[&[u8]]) -> impl Future<Output = Result<usize>> + Send
    where
        D: Sync,
    {
        AsyncPacketIo::send_batch(&*self.device, packets)
    }

    /// Reads up to `min(bufs.len(), lens.len())` packets, one per element,
    /// without blocking the calling thread, returning how many were
    /// received.
    ///
    /// The async counterpart of [`Handle::recv_batch`], with the same
    /// prefix contract: `Ok(n)` means packets were written to `bufs[..n]`
    /// in device order, with `lens[i]` the length of packet `i`; only
    /// `bufs[i][..lens[i]]` for `i < n` is meaningful; an empty `bufs` or
    /// `lens` gives `Ok(0)`. The future waits only for the first packet,
    /// then takes whatever further packets are ready without waiting
    /// again. The returned future is the device's own
    /// [`AsyncPacketIo::recv_batch`] future, unchanged, and must be polled
    /// as `send_async`'s is. There is no capability check and no fallback.
    ///
    /// This takes caller-owned buffers. For a stream of pooled packets, use
    /// `packet_stream` instead.
    ///
    /// # Errors
    ///
    /// As [`Handle::recv_batch`]: the error that kept the first packet from
    /// being received, and nothing was received. A failure after some
    /// packets were received is reported as `Ok(k)` and appears on the next
    /// call.
    ///
    /// # Cancellation
    ///
    /// Dropping the future before it completes is always safe and loses no
    /// packet beyond what dropping a single-packet receive in the same
    /// state would lose: packets a backend has taken but not yet returned
    /// stay queued on the device for the next receive.
    pub fn recv_batch_async(
        &self,
        bufs: &mut [&mut [u8]],
        lens: &mut [usize],
    ) -> impl Future<Output = Result<usize>> + Send
    where
        D: Sync,
    {
        AsyncPacketIo::recv_batch(&*self.device, bufs, lens)
    }
}

/// Mock-based tests of the facade's stream constructors (no privilege, no
/// real device).
#[cfg(all(test, feature = "async"))]
mod stream_tests {
    use std::future::Future;
    use std::sync::Arc;

    use futures::StreamExt;

    use super::*;

    /// A device with one packet, then `Disconnected`, reporting
    /// `NATIVE_ASYNC` or not.
    struct Mock {
        native: bool,
        packets: std::sync::Mutex<Vec<&'static [u8]>>,
    }

    impl Mock {
        fn handle(native: bool) -> Handle<Self> {
            Handle {
                device: Arc::new(Self {
                    native,
                    packets: std::sync::Mutex::new(vec![b"pkt"]),
                }),
                kind: DeviceKind::Tun,
            }
        }

        fn next(&self, buf: &mut [u8]) -> Result<usize> {
            let packet = self
                .packets
                .lock()
                .unwrap()
                .pop()
                .ok_or(Error::Disconnected)?;
            buf[..packet.len()].copy_from_slice(packet);
            Ok(packet.len())
        }
    }

    impl PacketIo for Mock {
        fn recv(&self, buf: &mut [u8]) -> Result<usize> {
            self.next(buf)
        }

        fn send(&self, buf: &[u8]) -> Result<usize> {
            Ok(buf.len())
        }
    }

    impl AsyncPacketIo for Mock {
        fn recv(&self, buf: &mut [u8]) -> impl Future<Output = Result<usize>> + Send {
            let result = self.next(buf);
            async move { result }
        }

        async fn send(&self, buf: &[u8]) -> Result<usize> {
            Ok(buf.len())
        }
    }

    impl CapabilityProvider for Mock {
        type Set = Capability;
        fn capabilities(&self) -> Capability {
            if self.native {
                Capability::NATIVE_ASYNC
            } else {
                Capability::empty()
            }
        }
    }

    #[test]
    fn packet_stream_rejects_a_zero_buf_len_on_both_branches() {
        for native in [true, false] {
            let handle = Mock::handle(native);
            assert!(matches!(handle.packet_stream(0), Err(Error::InvalidState)));
            assert_eq!(Arc::strong_count(&handle.device), 1, "native: {native}");
        }
    }

    #[test]
    fn packet_stream_yields_pooled_packets_on_both_branches() {
        for native in [true, false] {
            let handle = Mock::handle(native);
            let pool = PacketPool::new(2, 8).unwrap();
            let mut stream = handle.packet_stream_with_pool(pool.clone());
            let first = futures::executor::block_on(stream.next()).unwrap().unwrap();
            assert_eq!(first, *b"pkt", "native: {native}");
            // `first` is held across the next item on purpose. The thread
            // bridge reads ahead: once `first` is queued, its worker takes
            // the other slot for the next `recv` with no regard to the
            // consumer, so `available()` right after `first` races it. The
            // worker releases that slot when its `recv` fails and before it
            // queues the error, so once the error is received here exactly
            // `first`'s slot is out, on both branches.
            assert!(matches!(
                futures::executor::block_on(stream.next()),
                Some(Err(Error::Disconnected))
            ));
            assert_eq!(pool.available(), 1, "native: {native}");
            drop(first);
            assert_eq!(pool.available(), 2, "native: {native}");
            assert!(futures::executor::block_on(stream.next()).is_none());
        }
    }
}

#[cfg(all(test, feature = "linux", target_os = "linux"))]
mod native_linux_facade_tests {
    use super::*;

    #[test]
    fn native_provider_reports_async_without_opening_a_device() {
        let reactor = tunnel_lattice_backend_linux::Reactor::new().unwrap();
        let tunnel = Tunnel::with_reactor(reactor);
        assert!(tunnel.capabilities().contains(Capability::NATIVE_ASYNC));
        assert!(tunnel.capabilities().contains(Capability::MULTI_QUEUE));
    }

    #[test]
    #[ignore = "requires CAP_NET_ADMIN and /dev/net/tun"]
    fn native_facade_opens_device_and_constructs_packet_stream() {
        let reactor = tunnel_lattice_backend_linux::Reactor::new().unwrap();
        let tunnel = Tunnel::with_reactor(reactor);
        let device = tunnel
            .open(DeviceConfig::new(DeviceKind::Tun).with_mtu(1400))
            .unwrap();
        assert!(device.capabilities().contains(Capability::NATIVE_ASYNC));
        let stream = device.packet_stream(1400).unwrap();
        drop(stream);
    }
}

#[cfg(all(test, feature = "macos", target_os = "macos"))]
mod native_darwin_facade_tests {
    use super::*;

    #[test]
    fn native_provider_reports_only_supported_capabilities() {
        let reactor = tunnel_lattice_backend_darwin::Reactor::new().unwrap();
        let tunnel = Tunnel::with_reactor(reactor);
        assert!(tunnel.capabilities().contains(Capability::NATIVE_ASYNC));
        assert!(tunnel.capabilities().contains(Capability::DEVICE_MUTATION));
        assert!(tunnel.capabilities().contains(Capability::TAP_DEVICES));
        assert!(matches!(
            tunnel.open(DeviceConfig::new(DeviceKind::Tap).with_name("feth1")),
            Err(Error::Unsupported)
        ));
    }

    #[test]
    #[ignore = "requires macOS privileges to open utun"]
    fn native_facade_opens_utun_with_initial_mtu_and_packet_stream() {
        let reactor = tunnel_lattice_backend_darwin::Reactor::new().unwrap();
        let tunnel = Tunnel::with_reactor(reactor);
        let device = tunnel
            .open(DeviceConfig::new(DeviceKind::Tun).with_mtu(1400))
            .unwrap();
        assert_eq!(device.snapshot().unwrap().mtu, 1400);
        assert!(device.capabilities().contains(Capability::NATIVE_ASYNC));
        let stream = device.packet_stream(1400).unwrap();
        drop(stream);
    }
    #[test]
    #[ignore = "requires macOS privileges to open a feth pair and BPF"]
    fn native_facade_opens_tap_and_mutates_paired_interface() {
        let reactor = tunnel_lattice_backend_darwin::Reactor::new().unwrap();
        let tunnel = Tunnel::with_reactor(reactor);
        let mac = MacAddress::new([2, 0x4c, 0x41, 0x54, 0, 2]);
        let device = tunnel
            .open(
                DeviceConfig::new(DeviceKind::Tap)
                    .with_mtu(1400)
                    .with_mac(mac),
            )
            .unwrap();
        let before = device.snapshot().unwrap();
        assert_eq!(before.kind, DeviceKind::Tap);
        assert!(before.name.starts_with("feth"));
        assert_eq!(before.mtu, 1400);
        assert_eq!(before.recv_buffer_len(), 1418);
        assert!(device.capabilities().contains(Capability::NATIVE_ASYNC));
        assert!(device.capabilities().contains(Capability::MAC_MUTATION));
        assert_eq!(before.mac, Some(mac));
        drop(device.packet_stream(before.recv_buffer_len()).unwrap());
        device
            .apply(DeviceConfigPatch::new(before.id, None, Some(1300)).unwrap())
            .unwrap();
        let after = device.snapshot().unwrap();
        assert_eq!(after.id, before.id);
        assert_eq!(after.mtu, 1300);
        assert_eq!(after.mac, Some(mac));
    }
}

#[cfg(all(test, feature = "windows", target_os = "windows"))]
mod native_windows_facade_tests {
    use super::*;

    #[test]
    #[ignore = "requires Wintun DLL and Windows administrator privileges"]
    fn native_facade_opens_wintun_and_constructs_packet_stream() {
        let dll = std::env::var_os("WINTUN_TEST_DLL").expect("absolute trusted CI DLL");
        let reactor = tunnel_lattice_backend_windows::Reactor::new().unwrap();
        // SAFETY: CI downloads the pinned official Wintun DLL.
        let backend =
            unsafe { WindowsBackend::with_reactor(reactor, std::path::Path::new(&dll)) }.unwrap();
        let tunnel = Tunnel::new(backend);
        assert!(tunnel.capabilities().contains(Capability::NATIVE_ASYNC));
        assert!(!tunnel.capabilities().contains(Capability::TAP_DEVICES));
        assert!(matches!(
            tunnel.open(DeviceConfig::new(DeviceKind::Tap)),
            Err(Error::Unsupported)
        ));
        let device = tunnel
            .open(DeviceConfig::new(DeviceKind::Tun).with_mtu(1400))
            .unwrap();
        let before = device.snapshot().unwrap();
        assert!(matches!(
            tunnel.open(DeviceConfig::new(DeviceKind::Tun).with_name(&before.name)),
            Err(Error::AlreadyExists)
        ));
        assert_eq!(before.mtu, 1400);
        assert!(device.capabilities().contains(Capability::NATIVE_ASYNC));
        drop(device.packet_stream(1400).unwrap());
        device
            .apply(DeviceConfigPatch::new(before.id, None, Some(1300)).unwrap())
            .unwrap();
        assert_eq!(device.snapshot().unwrap().mtu, 1300);
    }
}
