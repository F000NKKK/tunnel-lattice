use super::*;
use std::{
    alloc::Layout,
    future::{Future, pending},
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

struct Device {
    calls: AtomicUsize,
    address: AtomicUsize,
    mode: usize,
}

impl Device {
    fn new(mode: usize) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            address: AtomicUsize::new(0),
            mode,
        }
    }
}

impl AsyncPacketIo for Device {
    async fn recv(&self, bytes: &mut [u8]) -> Result<usize> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.address
            .store(bytes.as_ptr() as usize, Ordering::Relaxed);
        match self.mode {
            1 => pending().await,
            2 => Err(Error::Disconnected),
            3 => Ok(bytes.len() + 1),
            _ => {
                bytes[..3].copy_from_slice(b"abc");
                Ok(3)
            }
        }
    }

    async fn send(&self, bytes: &[u8]) -> Result<usize> {
        Ok(bytes.len())
    }
}

fn pool() -> MateriaPool {
    MateriaPool::new(Layout::from_size_align(64, 64).unwrap(), 1).unwrap()
}

fn ready<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected immediate completion"),
    }
}

#[test]
fn moves_original_slot_and_exhaustion_does_not_read() {
    let pool = pool();
    let device = Device::new(0);
    let initial = pool.try_borrow().unwrap();
    let address = initial.as_ref().as_ptr() as usize;
    drop(initial);
    let source = PooledPacketSource::new(&device, &pool).unwrap();
    let packet = ready(source.recv_packet()).unwrap();
    assert_eq!(packet.as_ref(), b"abc");
    assert_eq!(packet.as_ref().as_ptr() as usize, address);
    assert_eq!(device.address.load(Ordering::Relaxed), address);
    assert!(matches!(
        ready(source.recv_packet()),
        Err(Error::PoolExhausted)
    ));
    assert_eq!(device.calls.load(Ordering::Relaxed), 1);
    let packet = std::thread::spawn(move || {
        assert_eq!(packet.as_ref().as_ptr() as usize, address);
        packet
    })
    .join()
    .unwrap();
    drop(packet);
    let packet = ready(source.recv_packet()).unwrap();
    assert_eq!(packet.as_ref().as_ptr() as usize, address);
    // The returned owner is independent of the source and pool handle.
    drop(pool);
    assert_eq!(packet.as_ref(), b"abc");
}

#[test]
fn dropping_pending_read_returns_slot() {
    let pool = pool();
    let device = Device::new(1);
    let source = PooledPacketSource::new(&device, &pool).unwrap();
    let mut future = Box::pin(source.recv_packet());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert!(pool.try_borrow().is_err());
    drop(future);
    assert!(pool.try_borrow().is_ok());
}

#[test]
fn device_errors_and_invalid_lengths_release_slot() {
    for mode in [2, 3] {
        let pool = pool();
        let device = Device::new(mode);
        let source = PooledPacketSource::new(&device, &pool).unwrap();
        let result = ready(source.recv_packet());
        if mode == 2 {
            assert!(matches!(result, Err(Error::Disconnected)));
        } else {
            assert!(matches!(result, Err(Error::BufferTooSmall)));
        }
        assert!(pool.try_borrow().is_ok());
    }
}
