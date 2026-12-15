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
