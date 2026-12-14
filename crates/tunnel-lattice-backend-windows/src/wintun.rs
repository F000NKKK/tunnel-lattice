//! Private Wintun loader, session ownership and native packet readiness.

use std::ffi::c_void;
use std::io;
use std::os::windows::io::BorrowedHandle;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use libloading::Library;
use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;

use crate::contract::{valid_ring_capacity, wide_name};
use crate::lifecycle::{Adapter, Lifecycle, Session, SessionSlot};
use crate::packet::PacketApi;

type CreateAdapter =
    unsafe extern "system" fn(*const u16, *const u16, *const c_void) -> *mut c_void;
type OpenAdapter = unsafe extern "system" fn(*const u16) -> *mut c_void;
type CloseAdapter = unsafe extern "system" fn(*mut c_void);
type GetAdapterLuid = unsafe extern "system" fn(*mut c_void, *mut NET_LUID_LH);
type StartSession = unsafe extern "system" fn(*mut c_void, u32) -> *mut c_void;
type EndSession = unsafe extern "system" fn(*mut c_void);
type GetReadWaitEvent = unsafe extern "system" fn(*mut c_void) -> *mut c_void;
type ReceivePacket = unsafe extern "system" fn(*mut c_void, *mut u32) -> *mut u8;
type ReleaseReceivePacket = unsafe extern "system" fn(*mut c_void, *const u8);
type AllocateSendPacket = unsafe extern "system" fn(*mut c_void, u32) -> *mut u8;
type SendPacket = unsafe extern "system" fn(*mut c_void, *const u8);

/// Keeps the DLL loaded while any adapter or session may call its functions.
struct Api {
    create_adapter: CreateAdapter,
    open_adapter: OpenAdapter,
    close_adapter: CloseAdapter,
    get_adapter_luid: GetAdapterLuid,
    start_session: StartSession,
    end_session: EndSession,
    get_read_wait_event: GetReadWaitEvent,
    receive_packet: ReceivePacket,
    release_receive_packet: ReleaseReceivePacket,
    allocate_send_packet: AllocateSendPacket,
    send_packet: SendPacket,
    _library: Library,
}

impl Api {
    /// Load only an explicitly identified, trusted Wintun DLL.
    ///
    /// # Safety
    /// The caller must ensure the path identifies a trusted DLL implementing
    /// the Wintun 0.14.1 ABI, and that loading all of its transitive DLL
    /// dependencies is safe and trusted too. An absolute path does not by
    /// itself restrict the Windows search path for dependencies. Loading and
    /// unloading execute initialization and termination code, respectively;
    /// both must be safe in the caller's process.
    unsafe fn load(path: &Path) -> io::Result<Arc<Self>> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Wintun path must be absolute",
            ));
        }
        // SAFETY: The caller vouches for the DLL and its initialization code.
        let library = unsafe { Library::new(path) }.map_err(io::Error::other)?;
        // SAFETY: The caller guarantees these exported names have the official
        // Wintun signatures; Api retains the DLL until after all uses end.
        unsafe {
            Ok(Arc::new(Self {
                create_adapter: *library
                    .get(b"WintunCreateAdapter\0")
                    .map_err(io::Error::other)?,
                open_adapter: *library
                    .get(b"WintunOpenAdapter\0")
                    .map_err(io::Error::other)?,
                close_adapter: *library
                    .get(b"WintunCloseAdapter\0")
                    .map_err(io::Error::other)?,
                get_adapter_luid: *library
                    .get(b"WintunGetAdapterLUID\0")
                    .map_err(io::Error::other)?,
                start_session: *library
                    .get(b"WintunStartSession\0")
                    .map_err(io::Error::other)?,
                end_session: *library
                    .get(b"WintunEndSession\0")
                    .map_err(io::Error::other)?,
                get_read_wait_event: *library
                    .get(b"WintunGetReadWaitEvent\0")
                    .map_err(io::Error::other)?,
                receive_packet: *library
                    .get(b"WintunReceivePacket\0")
                    .map_err(io::Error::other)?,
                release_receive_packet: *library
                    .get(b"WintunReleaseReceivePacket\0")
                    .map_err(io::Error::other)?,
                allocate_send_packet: *library
                    .get(b"WintunAllocateSendPacket\0")
                    .map_err(io::Error::other)?,
                send_packet: *library
                    .get(b"WintunSendPacket\0")
                    .map_err(io::Error::other)?,
                _library: library,
            }))
        }
    }
}

// SAFETY: a caller of Api::load guarantees that the DLL implements Wintun
// 0.14.1, including buffer lifetime and send/receive ownership semantics.
unsafe impl PacketApi for Api {
    unsafe fn receive(&self, session: NonNull<c_void>) -> io::Result<(NonNull<u8>, usize)> {
        let mut size = 0u32;
        // SAFETY: caller provides a live session and size is writable.
        let packet = unsafe { (self.receive_packet)(session.as_ptr(), &mut size) };
        let packet = NonNull::new(packet).ok_or_else(io::Error::last_os_error)?;
        Ok((packet, size as usize))
    }

    unsafe fn release(&self, session: NonNull<c_void>, packet: NonNull<u8>) {
        // SAFETY: caller owns this received packet for this live session.
        unsafe { (self.release_receive_packet)(session.as_ptr(), packet.as_ptr()) };
    }

    unsafe fn allocate(&self, session: NonNull<c_void>, len: u32) -> io::Result<NonNull<u8>> {
        // SAFETY: caller provides a live session and a validated length.
        let packet = unsafe { (self.allocate_send_packet)(session.as_ptr(), len) };
        NonNull::new(packet).ok_or_else(io::Error::last_os_error)
    }

    unsafe fn commit(&self, session: NonNull<c_void>, packet: NonNull<u8>) {
        // SAFETY: caller owns this allocated send packet for this session.
        unsafe { (self.send_packet)(session.as_ptr(), packet.as_ptr()) };
    }
}

// SAFETY: Wintun's adapter operations can be called from different threads.
// The adapter is reference counted, its session retains ownership, and
// the DLL is held until the last native object is released.
unsafe impl Send for Adapter<Api> {}
unsafe impl Sync for Adapter<Api> {}

// SAFETY: moving a Wintun session between threads is supported by Wintun.
// SharedSession serializes native operations and session destruction;
// no generic or fake Session receives this assertion.
unsafe impl Send for Session<Api> {}

impl Lifecycle for Api {
    unsafe fn close_adapter(&self, handle: NonNull<c_void>) {
        // SAFETY: forwarded from the Lifecycle contract.
        unsafe { (self.close_adapter)(handle.as_ptr()) };
    }
    unsafe fn end_session(&self, handle: NonNull<c_void>) {
        // SAFETY: forwarded from the Lifecycle contract.
        unsafe { (self.end_session)(handle.as_ptr()) };
    }
}

// WintunCloseAdapter removes an adapter created with WintunCreateAdapter;
// opening an existing adapter does not itself create one. Callers must not
// assume the two acquisition paths have identical lifecycle effects.
impl Adapter<Api> {
    fn luid(&self) -> io::Result<NET_LUID_LH> {
        // SAFETY: NET_LUID_LH is an integer union; zero is a valid initializer.
        let mut luid: NET_LUID_LH = unsafe { std::mem::zeroed() };
        // SAFETY: the live adapter and writable LUID outlive the call.
        unsafe { (self.api.get_adapter_luid)(self.handle.as_ptr(), &mut luid) };
        // SAFETY: Value is the integer view of the initialized union.
        if unsafe { luid.Value } == 0 {
            return Err(io::Error::other("Wintun returned a zero interface LUID"));
        }
        Ok(luid)
    }

    fn snapshot(&self) -> tunnel_lattice_core::Result<tunnel_lattice_model::Device> {
        let luid = self.luid().map_err(crate::observe::io_error)?;
        let mut device = crate::observe::snapshot(luid)?;
        device.mtu = crate::mtu::read(luid)?.effective();
        Ok(device)
    }

    fn set_mtu(&self, mtu: u16) -> tunnel_lattice_core::Result<()> {
        crate::mtu::set(self.luid().map_err(crate::observe::io_error)?, mtu)
    }

    fn create(api: Arc<Api>, name: &str, tunnel_type: &str) -> io::Result<Arc<Self>> {
        let name = wide_name(name)?;
        let tunnel_type = wide_name(tunnel_type)?;
        // SAFETY: Api guarantees the ABI and retains the DLL; strings are
        // valid NUL-terminated UTF-16 for the duration of this call.
        let handle =
            unsafe { (api.create_adapter)(name.as_ptr(), tunnel_type.as_ptr(), ptr::null()) };
        let handle = NonNull::new(handle).ok_or_else(io::Error::last_os_error)?;
        // SAFETY: Wintun returned a fresh owned adapter handle.
        Ok(unsafe { Self::from_handle(api, handle) })
    }

    fn open(api: Arc<Api>, name: &str) -> io::Result<Arc<Self>> {
        let name = wide_name(name)?;
        // SAFETY: Api retains the DLL and name is valid NUL-terminated UTF-16.
        let handle = unsafe { (api.open_adapter)(name.as_ptr()) };
        let handle = NonNull::new(handle).ok_or_else(io::Error::last_os_error)?;
        // SAFETY: Wintun returned a fresh owned adapter handle.
        Ok(unsafe { Self::from_handle(api, handle) })
    }
}

impl Session<Api> {
    fn start(adapter: Arc<Adapter<Api>>, capacity: u32) -> io::Result<Self> {
        if !valid_ring_capacity(capacity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Wintun ring capacity",
            ));
        }
        // SAFETY: The Arc keeps the adapter and DLL live during and after
        // this call, and capacity meets Wintun's documented constraints.
        let handle = unsafe { (adapter.api.start_session)(adapter.handle.as_ptr(), capacity) };
        let handle = NonNull::new(handle).ok_or_else(io::Error::last_os_error)?;
        // SAFETY: Wintun returned a fresh session for this adapter.
        Ok(unsafe { Self::from_handle(adapter, handle) })
    }
}

impl Session<Api> {
    /// Borrows the receive event from the session; Wintun owns and closes it.
    fn read_event(&self) -> io::Result<BorrowedHandle<'_>> {
        // SAFETY: self owns a live session and the loaded DLL has the
        // Wintun ABI. The returned event belongs to this session.
        let raw = unsafe { (self.api().get_read_wait_event)(self.handle().as_ptr()) };
        if raw.is_null() || raw as isize == -1 {
            return Err(io::Error::other("Wintun returned an invalid read event"));
        }
        // SAFETY: the session keeps the event live for this borrow.
        Ok(unsafe { BorrowedHandle::borrow_raw(raw) })
    }

    /// Receives with native event readiness, one pending reader per session.
    ///
    /// The exclusive borrow prevents a second reader from consuming an
    /// auto-reset event. No receive buffer is retained across an await and
    /// cancellation drops only the event wait, not the session or a packet.
    /// Always retry receive before arming another wait: cancellation can
    /// race with signal consumption, but the packet remains in the ring.
    #[cfg(feature = "async")]
    async fn recv_async(
        &mut self,
        reactor: &async_lattice::native::Reactor,
        out: &mut [u8],
    ) -> Result<usize, crate::packet::ReceiveError> {
        use crate::packet::ReceiveError;

        loop {
            match self.try_receive_into(out) {
                Err(ReceiveError::NoData) => {}
                result => return result,
            }
            let event = self.read_event().map_err(ReceiveError::Io)?;
            // SAFETY: WintunGetReadWaitEvent returns a live Windows event
            // suitable for waiting. The reactor owns a duplicate until the
            // one-shot wait completes or is cancelled.
            let wait = unsafe { reactor.wait_event(event) }.map_err(ReceiveError::Io)?;
            wait.await.map_err(ReceiveError::Io)?;
        }
    }
}

/// Keeps adapter identity alive independently of the running ring session.
/// All transitions require exclusive access. An eventual public provider
/// must coordinate them with pending packet operations before exposing
/// shared device handles.
struct ManagedSession {
    session: SessionSlot<Session<Api>>,
    adapter: Arc<Adapter<Api>>,
    capacity: u32,
}

impl ManagedSession {
    fn start(adapter: Arc<Adapter<Api>>, capacity: u32) -> io::Result<Self> {
        let session = Session::start(adapter.clone(), capacity)?;
        Ok(Self {
            session: SessionSlot::new(session),
            adapter,
            capacity,
        })
    }

    fn set_up(&mut self, up: bool) -> io::Result<()> {
        self.session
            .set_up(up, || Session::start(self.adapter.clone(), self.capacity))
    }

    fn session(&mut self) -> tunnel_lattice_core::Result<&mut Session<Api>> {
        self.session
            .get_mut()
            .ok_or(tunnel_lattice_core::Error::InvalidState)
    }

    fn snapshot(&self) -> tunnel_lattice_core::Result<tunnel_lattice_model::Device> {
        self.adapter.snapshot()
    }
}

#[cfg(all(test, feature = "async"))]
mod traffic_test;

/// Shared asynchronous data plane. Native packet operations and lifecycle
/// transitions use the same short-lived mutex; no guard crosses an await.
/// A generation identifies a running session, even across a rapid Down/Up.
/// Only one reader may arm the auto-reset event, but queued readers can be
/// cancelled independently through Async Lattice's FIFO semaphore.
#[cfg(feature = "async")]
struct SharedSession {
    state: std::sync::Mutex<(u64, ManagedSession)>,
    changed: async_lattice::runtime::signal::ChangeSignal,
    readers: Arc<async_lattice::runtime::semaphore::Semaphore>,
    reactor: async_lattice::native::Reactor,
}

#[cfg(feature = "async")]
impl SharedSession {
    fn new(device: ManagedSession, reactor: async_lattice::native::Reactor) -> Self {
        Self {
            state: std::sync::Mutex::new((0, device)),
            changed: async_lattice::runtime::signal::ChangeSignal::new(),
            readers: async_lattice::runtime::semaphore::Semaphore::new(1),
            reactor,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (u64, ManagedSession)> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_up(&self, up: bool) -> tunnel_lattice_core::Result<()> {
        {
            let mut state = self.lock();
            if state.1.session().is_ok() == up {
                return Ok(());
            }
            let generation = state
                .0
                .checked_add(1)
                .ok_or(tunnel_lattice_core::Error::InvalidState)?;
            state.1.set_up(up).map_err(crate::observe::io_error)?;
            state.0 = generation;
        }
        // Never invoke a task waker while the native state is locked.
        self.changed.notify();
        Ok(())
    }

    fn generation(&self) -> tunnel_lattice_core::Result<u64> {
        let mut state = self.lock();
        state.1.session()?;
        Ok(state.0)
    }

    fn snapshot(&self) -> tunnel_lattice_core::Result<tunnel_lattice_model::Device> {
        self.lock().1.snapshot()
    }

    async fn recv(&self, out: &mut [u8]) -> tunnel_lattice_core::Result<usize> {
        use crate::packet::ReceiveError;
        use async_lattice::runtime::race::{Either, race};
        use tunnel_lattice_core::Error;

        let generation = self.generation()?;
        // A queued reader must observe Down even if the current reader
        // is not polled again. Delayed notifications are rechecked.
        let _reader = loop {
            let listener = self.changed.listen();
            if self.generation().ok() != Some(generation) {
                return Err(Error::Disconnected);
            }
            if let Either::Second(permit) = race(listener.wait(), self.readers.acquire()).await {
                break permit.map_err(|_| Error::Disconnected)?;
            }
        };
        loop {
            let listener = self.changed.listen();
            let wait = {
                let mut state = self.lock();
                if state.0 != generation {
                    return Err(Error::Disconnected);
                }
                let session = state.1.session()?;
                match session.try_receive_into(out) {
                    Ok(n) => return Ok(n),
                    Err(ReceiveError::NoData) => {}
                    Err(error) => return Err(map_receive(error)),
                }
                let event = session.read_event().map_err(crate::observe::io_error)?;
                // SAFETY: Wintun owns a live event while the session is
                // locked. The reactor duplicates it before we unlock; its
                // callback never touches the session or ring.
                unsafe { self.reactor.wait_event(event) }.map_err(crate::observe::io_error)?
            };
            // Both branches recheck generation before touching the ring.
            // A delayed notification from a previous transition is harmless.
            if let Either::Second(result) = race(listener.wait(), wait).await {
                result.map_err(crate::observe::io_error)?;
            }
        }
    }

    async fn send(&self, packet: &[u8]) -> tunnel_lattice_core::Result<usize> {
        use crate::packet::SendError;
        use async_lattice::runtime::race::race;
        use std::time::{Duration, Instant};
        use tunnel_lattice_core::Error;

        let generation = self.generation()?;
        let mut backoff = Duration::from_millis(1);
        loop {
            let listener = self.changed.listen();
            {
                let mut state = self.lock();
                if state.0 != generation {
                    return Err(Error::Disconnected);
                }
                match state.1.session()?.try_send(packet) {
                    Ok(n) => return Ok(n),
                    Err(SendError::RingFull) => {}
                    Err(error) => return Err(map_send(error)),
                }
            }
            // Wintun has no writable event. Only an unallocated send can
            // wait here; cancellation never leaves an outstanding ring slot.
            let _ = race(
                listener.wait(),
                self.reactor.sleep_until(Instant::now() + backoff),
            )
            .await;
            backoff = (backoff * 2).min(Duration::from_millis(8));
        }
    }
}

#[cfg(feature = "async")]
fn map_receive(error: crate::packet::ReceiveError) -> tunnel_lattice_core::Error {
    use crate::packet::ReceiveError;
    use tunnel_lattice_core::{Error, PlatformErrorCode};
    match error {
        ReceiveError::BufferTooSmall { .. } => Error::BufferTooSmall,
        ReceiveError::InvalidPacketLength => Error::InvalidState,
        ReceiveError::Disconnected => Error::Disconnected,
        ReceiveError::CorruptRing => Error::Platform(PlatformErrorCode::Windows(13)),
        ReceiveError::NoData => Error::Platform(PlatformErrorCode::Windows(259)),
        ReceiveError::Io(error) => crate::observe::io_error(error),
    }
}

#[cfg(feature = "async")]
fn map_send(error: crate::packet::SendError) -> tunnel_lattice_core::Error {
    use crate::packet::SendError;
    use tunnel_lattice_core::{Error, PlatformErrorCode};
    match error {
        SendError::InvalidPacketLength => Error::InvalidState,
        SendError::Disconnected => Error::Disconnected,
        SendError::RingFull => Error::Platform(PlatformErrorCode::Windows(111)),
        SendError::Io(error) => crate::observe::io_error(error),
    }
}

/// A native Windows TUN provider using an explicitly trusted Wintun DLL.
///
/// Loading is separate from opening an interface. The provider shares the
/// application's existing Async Lattice reactor and starts no packet worker.
#[cfg(feature = "async")]
#[derive(Clone)]
pub struct WindowsBackend {
    api: Arc<Api>,
    reactor: async_lattice::native::Reactor,
}

#[cfg(feature = "async")]
impl WindowsBackend {
    /// Loads Wintun 0.14.1 from an absolute DLL path.
    ///
    /// # Safety
    ///
    /// The caller must trust the DLL, its initialization and termination
    /// code, its dependencies, and its Wintun ABI. The path alone does not
    /// constrain dependency search. No interface is opened here.
    pub unsafe fn with_reactor(
        reactor: async_lattice::native::Reactor,
        dll: &Path,
    ) -> tunnel_lattice_core::Result<Self> {
        if !dll.is_absolute() {
            return Err(tunnel_lattice_core::Error::InvalidState);
        }
        // SAFETY: the public caller accepts the complete DLL trust contract.
        let api =
            unsafe { Api::load(dll) }.map_err(|_| tunnel_lattice_core::Error::DriverUnavailable)?;
        Ok(Self { api, reactor })
    }
}

/// A native Windows TUN device. Packet operations share its Wintun session.
#[cfg(feature = "async")]
pub struct WindowsDevice {
    shared: SharedSession,
    id: tunnel_lattice_model::DeviceId,
}

#[cfg(feature = "async")]
impl tunnel_lattice_platform::DeviceProvider for WindowsBackend {
    type DeviceConfig = tunnel_lattice_model::DeviceConfig;
    type Device = WindowsDevice;

    fn open(&self, config: Self::DeviceConfig) -> tunnel_lattice_core::Result<Self::Device> {
        use tunnel_lattice_core::Error;
        use tunnel_lattice_model::DeviceKind;

        if config.kind != DeviceKind::Tun {
            return Err(Error::Unsupported);
        }
        if config.mac.is_some() {
            return Err(Error::InvalidState);
        }
        let mtu = config
            .mtu
            .map(|mtu| u16::try_from(mtu).map_err(|_| Error::InvalidState))
            .transpose()?;
        if mtu.is_some_and(|mtu| mtu < 1280) {
            return Err(Error::InvalidState);
        }
        // Create-only semantics: don't adopt an existing named adapter.
        // Generated names are process-local unique, and the OS remains
        // authoritative for collisions with other processes.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = config.name.unwrap_or_else(|| {
            format!(
                "lattice-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            )
        });
        let wide = wide_name(&name).map_err(crate::observe::io_error)?;
        // Best-effort preflight, not an atomic reservation. Reject a name
        // already used by any network interface, not only Wintun.
        use windows_sys::Win32::NetworkManagement::IpHelper::ConvertInterfaceAliasToLuid;
        // SAFETY: NET_LUID_LH is an integer union.
        let mut existing: NET_LUID_LH = unsafe { std::mem::zeroed() };
        // SAFETY: wide is NUL terminated and existing is writable.
        let status = unsafe { ConvertInterfaceAliasToLuid(wide.as_ptr(), &mut existing) };
        match status {
            0 => return Err(Error::AlreadyExists),
            87 | 2 | 1168 => {}
            code => {
                return Err(Error::Platform(
                    tunnel_lattice_core::PlatformErrorCode::Windows(code),
                ));
            }
        }
        let adapter = Adapter::create(self.api.clone(), &name, "Lattice")
            .map_err(crate::observe::io_error)?;
        let observed = adapter.snapshot()?;
        if observed.name != name {
            return Err(Error::AlreadyExists);
        }
        let managed =
            ManagedSession::start(adapter.clone(), 0x20_000).map_err(crate::observe::io_error)?;
        if let Some(mtu) = mtu {
            adapter.set_mtu(mtu)?;
        }
        Ok(WindowsDevice {
            shared: SharedSession::new(managed, self.reactor.clone()),
            id: observed.id,
        })
    }
}

#[cfg(feature = "async")]
impl tunnel_lattice_platform::CapabilityProvider for WindowsBackend {
    fn capabilities(&self) -> tunnel_lattice_platform::Capability {
        use tunnel_lattice_platform::Capability;
        Capability::DEVICE_MUTATION | Capability::NATIVE_ASYNC
    }
}

#[cfg(feature = "async")]
impl tunnel_lattice_platform::CapabilityProvider for WindowsDevice {
    fn capabilities(&self) -> tunnel_lattice_platform::Capability {
        use tunnel_lattice_platform::Capability;
        Capability::DEVICE_MUTATION | Capability::NATIVE_ASYNC
    }
}

#[cfg(feature = "async")]
impl tunnel_lattice_platform::DeviceObserver for WindowsDevice {
    type Device = tunnel_lattice_model::Device;

    fn id(&self) -> tunnel_lattice_model::DeviceId {
        self.id
    }

    fn snapshot(&self) -> tunnel_lattice_core::Result<Self::Device> {
        let device = self.shared.snapshot()?;
        if device.id != self.id {
            return Err(tunnel_lattice_core::Error::NotFound);
        }
        Ok(device)
    }
}

#[cfg(feature = "async")]
impl tunnel_lattice_platform::DeviceMutator for WindowsDevice {
    type DeviceConfigPatch = tunnel_lattice_model::DeviceConfigPatch;

    fn apply(&self, patch: Self::DeviceConfigPatch) -> tunnel_lattice_core::Result<()> {
        use tunnel_lattice_core::Error;
        use tunnel_lattice_model::DesiredAdminState;

        if patch.device_id() != self.id || patch.mac().is_some() {
            return Err(Error::InvalidState);
        }
        let mtu = patch
            .mtu()
            .map(|mtu| u16::try_from(mtu).map_err(|_| Error::InvalidState))
            .transpose()?;
        if mtu.is_some_and(|mtu| mtu < 1280) {
            return Err(Error::InvalidState);
        }
        let up = match patch.admin_state() {
            None => None,
            Some(DesiredAdminState::Up) => Some(true),
            Some(DesiredAdminState::Down) => Some(false),
            Some(_) => return Err(Error::Unsupported),
        };
        let changed = {
            let mut state = self.shared.lock();
            let luid = state.1.adapter.luid().map_err(crate::observe::io_error)?;
            // SAFETY: the integer view of the initialized LUID.
            if unsafe { luid.Value } != self.id.value() {
                return Err(Error::NotFound);
            }
            let transition = up.filter(|&up| state.1.session().is_ok() != up);
            let next = if transition.is_some() {
                Some(state.0.checked_add(1).ok_or(Error::InvalidState)?)
            } else {
                None
            };
            let previous = if mtu.is_some() && transition.is_some() {
                Some(crate::mtu::read(luid)?)
            } else {
                None
            };
            if let Some(mtu) = mtu {
                crate::mtu::set(luid, mtu)?;
            }
            if let Some(up) = transition
                && let Err(error) = state.1.set_up(up)
            {
                if let Some(previous) = previous {
                    crate::mtu::restore(luid, previous);
                }
                return Err(crate::observe::io_error(error));
            }
            if let Some(next) = next {
                state.0 = next;
            }
            next.is_some()
        };
        if changed {
            self.shared.changed.notify();
        }
        Ok(())
    }
}

#[cfg(feature = "async")]
impl tunnel_lattice_platform::AsyncPacketIo for WindowsDevice {
    async fn recv(&self, buf: &mut [u8]) -> tunnel_lattice_core::Result<usize> {
        self.shared.recv(buf).await
    }

    async fn send(&self, buf: &[u8]) -> tunnel_lattice_core::Result<usize> {
        self.shared.send(buf).await
    }
}

#[cfg(feature = "async")]
impl tunnel_lattice_platform::PacketIo for WindowsDevice {
    fn recv(&self, buf: &mut [u8]) -> tunnel_lattice_core::Result<usize> {
        use crate::packet::ReceiveError;
        use std::time::Duration;
        use tunnel_lattice_core::Error;

        let generation = self.shared.generation()?;
        // Blocking API: never drive the caller's reactor recursively.
        // Share admission with async readers; bounded sleep is only for
        // this explicitly synchronous operation.
        let _reader = loop {
            if self.shared.generation().ok() != Some(generation) {
                return Err(Error::Disconnected);
            }
            if let Ok(permit) = self.shared.readers.try_acquire() {
                break permit;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };

        loop {
            let event = {
                let mut state = self.shared.lock();
                if state.0 != generation {
                    return Err(Error::Disconnected);
                }
                let session = state.1.session()?;
                match session.try_receive_into(buf) {
                    Err(ReceiveError::NoData) => {}
                    result => return result.map_err(map_receive),
                }
                session
                    .read_event()
                    .and_then(|event| event.try_clone_to_owned())
                    .map_err(crate::observe::io_error)?
            };
            // SAFETY: the owned duplicate survives the entire native wait,
            // even if another thread ends the session. Timeout bounds the
            // delay before checking the generation again after Down.
            match unsafe { WaitForSingleObject(event.as_raw_handle(), 25) } {
                WAIT_OBJECT_0 | WAIT_TIMEOUT => {}
                WAIT_FAILED => return Err(crate::observe::io_error(io::Error::last_os_error())),
                _ => return Err(Error::InvalidState),
            }
        }
    }

    fn send(&self, buf: &[u8]) -> tunnel_lattice_core::Result<usize> {
        use crate::packet::SendError;
        use std::time::Duration;
        use tunnel_lattice_core::Error;

        let generation = self.shared.generation()?;
        let mut backoff = Duration::from_millis(1);
        loop {
            {
                let mut state = self.shared.lock();
                if state.0 != generation {
                    return Err(Error::Disconnected);
                }
                match state.1.session()?.try_send(buf) {
                    Err(SendError::RingFull) => {}
                    result => return result.map_err(map_send),
                }
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_millis(8));
        }
    }
}

#[cfg(all(test, feature = "async"))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "requires Wintun 0.14.1 DLL and Windows administrator privileges"]
    fn real_adapter_snapshot_uses_native_luid_and_alias() {
        let path = std::env::var_os("WINTUN_TEST_DLL").expect("absolute path to trusted CI DLL");
        // SAFETY: CI explicitly downloads the pinned official Wintun DLL.
        let api = unsafe { Api::load(Path::new(&path)) }.unwrap();
        let name = format!("lattice-observe-{}", std::process::id());
        let adapter = Adapter::create(api, &name, "Lattice").unwrap();
        let before = adapter.snapshot().unwrap();
        assert_eq!(before.name, name);
        assert!(before.mtu > 0);
        assert_ne!(before.id.value(), 0);
        assert_eq!(before.kind, tunnel_lattice_model::DeviceKind::Tun);
        let session = Session::start(adapter.clone(), 0x20_000).unwrap();
        let during = adapter.snapshot().unwrap();
        assert_eq!(during.id, before.id);
        assert_eq!(during.name, before.name);
        drop(session);
        assert_eq!(adapter.snapshot().unwrap().id, before.id);
    }

    #[test]
    #[ignore = "requires Wintun 0.14.1 DLL and Windows administrator privileges"]
    fn real_adapter_updates_both_ip_mtu_values() {
        let path = std::env::var_os("WINTUN_TEST_DLL").expect("absolute path to trusted CI DLL");
        // SAFETY: CI explicitly downloads the pinned official Wintun DLL.
        let api = unsafe { Api::load(Path::new(&path)) }.unwrap();
        let name = format!("lattice-mtu-{}", std::process::id());
        let adapter = Adapter::create(api, &name, "Lattice").unwrap();
        let _session = Session::start(adapter.clone(), 0x20_000).unwrap();
        let luid = adapter.luid().unwrap();
        let before = adapter.snapshot().unwrap();
        for mtu in [1400, 1300] {
            adapter.set_mtu(mtu).unwrap();
            let pair = crate::mtu::read(luid).unwrap();
            assert_eq!(pair.v4, u32::from(mtu));
            assert_eq!(pair.v6, u32::from(mtu));
            let after = adapter.snapshot().unwrap();
            assert_eq!(after.id, before.id);
            assert_eq!(after.name, before.name);
            assert_eq!(after.mtu, u32::from(mtu));
        }
    }

    #[test]
    #[ignore = "requires Wintun 0.14.1 DLL and Windows administrator privileges"]
    fn real_managed_session_restarts_without_replacing_adapter() {
        use tunnel_lattice_model::AdminState;

        let path = std::env::var_os("WINTUN_TEST_DLL").expect("absolute path to trusted CI DLL");
        // SAFETY: CI explicitly downloads the pinned official Wintun DLL.
        let api = unsafe { Api::load(Path::new(&path)) }.unwrap();
        let name = format!("lattice-admin-{}", std::process::id());
        let adapter = Adapter::create(api, &name, "Lattice").unwrap();
        let mut device = ManagedSession::start(adapter, 0x20_000).unwrap();
        let first = device.snapshot().unwrap();
        let wait_state = |device: &ManagedSession, expected: AdminState| {
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                let current = device.snapshot().unwrap();
                assert_eq!(current.id, first.id);
                assert_eq!(current.name, first.name);
                if current.admin_state == expected {
                    break;
                }
                assert!(Instant::now() < until, "unexpected state: {current:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait_state(&device, AdminState::Up);
        for _ in 0..2 {
            device.set_up(false).unwrap();
            device.set_up(false).unwrap();
            assert!(matches!(
                device.session(),
                Err(tunnel_lattice_core::Error::InvalidState)
            ));
            wait_state(&device, AdminState::Down);
            device.set_up(true).unwrap();
            device.set_up(true).unwrap();
            assert!(device.session().is_ok());
            wait_state(&device, AdminState::Up);
        }
    }

    #[test]
    #[ignore = "requires Wintun 0.14.1 DLL and Windows administrator privileges"]
    fn real_shared_readers_reject_old_generation_after_restart() {
        use std::{
            future::Future,
            task::{Context, Poll, Waker},
        };
        use tunnel_lattice_core::Error;

        let path = std::env::var_os("WINTUN_TEST_DLL").expect("absolute path to trusted CI DLL");
        // SAFETY: CI explicitly downloads the pinned official Wintun DLL.
        let api = unsafe { Api::load(Path::new(&path)) }.unwrap();
        let name = format!("lattice-shared-{}", std::process::id());
        let adapter = Adapter::create(api, &name, "Lattice").unwrap();
        let reactor = async_lattice::native::Reactor::new().unwrap();
        let device = SharedSession::new(
            ManagedSession::start(adapter, 0x20_000).unwrap(),
            reactor.clone(),
        );
        let before = device.snapshot().unwrap();
        let mut second_buf = vec![0; 65535];
        let mut cx = Context::from_waker(Waker::noop());
        // Drain any startup traffic until the first reader is genuinely
        // pending. The next reader must queue behind that event waiter.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut first = loop {
            assert!(Instant::now() < deadline);
            let mut read = Box::pin(async {
                let mut packet = vec![0; 65535];
                device.recv(&mut packet).await
            });
            match read.as_mut().poll(&mut cx) {
                Poll::Pending => break read,
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(error)) => panic!("read failed: {error:?}"),
            }
        };
        let mut second = Box::pin(device.recv(&mut second_buf));
        assert!(second.as_mut().poll(&mut cx).is_pending());

        device.set_up(false).unwrap();
        device.set_up(true).unwrap();
        assert_eq!(device.snapshot().unwrap().id, before.id);
        let (first_result, second_result) = reactor
            .block_on_until(Instant::now() + Duration::from_secs(2), async {
                async_lattice::join!(first.as_mut(), second.as_mut())
            })
            .unwrap();
        assert!(matches!(first_result, Err(Error::Disconnected)));
        assert!(matches!(second_result, Err(Error::Disconnected)));
        assert_eq!(device.readers.available_permits(), 1);
    }

    #[test]
    #[ignore = "requires Wintun 0.14.1 DLL and Windows administrator privileges"]
    fn real_session_read_event_can_be_cancelled_and_rearmed() {
        let path = std::env::var_os("WINTUN_TEST_DLL").expect("absolute path to trusted CI DLL");
        // SAFETY: CI explicitly downloads the pinned official Wintun DLL.
        let api = unsafe { Api::load(Path::new(&path)) }.unwrap();
        let name = format!("lattice-native-{}", std::process::id());
        let adapter = Adapter::create(api, &name, "Lattice").unwrap();
        let mut session = Session::start(adapter, 0x20_000).unwrap();
        let reactor = async_lattice::native::Reactor::new().unwrap();
        let mut packet = vec![0; 65535];

        // Startup traffic (e.g. IPv6) may exist. Drain it and require two
        // independently cancelled reads, without assuming the initial
        // ring is empty or configuring host addresses/routes.
        for _ in 0..2 {
            let stop = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(Instant::now() < stop, "could not observe an empty ring");
                match reactor.block_on_until(
                    Instant::now() + Duration::from_millis(100),
                    session.recv_async(&reactor, &mut packet),
                ) {
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => break,
                    Ok(Ok(len)) => assert!(len <= packet.len()),
                    other => panic!("unexpected native read result: {other:?}"),
                }
            }
            // The original event is still owned by Wintun; cancellation
            // only closes the reactor's duplicate.
            drop(session.read_event().unwrap().try_clone_to_owned().unwrap());
        }
    }
}
