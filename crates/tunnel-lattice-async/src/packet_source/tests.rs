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
            assert!(matches!(
                result,
                Err(Error::InvalidReceiveCount {
                    capacity: 64,
                    actual: 65
                })
            ));
        }
        assert!(pool.try_borrow().is_ok());
    }
}

#[test]
fn pooled_receive_forwards_the_original_payload_as_one_borrowed_packet() {
    use crate::{AsyncPacketPartsSink, PacketParts};

    struct Sink<'a> {
        pool: &'a MateriaPool,
        header: &'a [u8],
        payload_address: usize,
        writes: AtomicUsize,
        fail: AtomicUsize,
    }

    impl AsyncPacketPartsSink for Sink<'_> {
        async fn send_parts(&self, packet: PacketParts<'_>) -> Result<usize> {
            assert!(
                self.pool.try_borrow().is_err(),
                "packet still owns the slot"
            );
            assert_eq!(packet.part_count(), 2);
            let mut ranges = packet.iter();
            let header = ranges.next().unwrap();
            let payload = ranges.next().unwrap();
            assert!(ranges.next().is_none());
            assert_eq!(header, b"head");
            assert_eq!(header.as_ptr(), self.header.as_ptr());
            assert_eq!(payload, b"abc");
            assert_eq!(payload.as_ptr() as usize, self.payload_address);
            self.writes.fetch_add(1, Ordering::Relaxed);
            if self.fail.load(Ordering::Relaxed) != 0 {
                Err(Error::Disconnected)
            } else {
                Ok(packet.byte_len())
            }
        }
    }

    let pool = pool();
    let device = Device::new(0);
    let source = PooledPacketSource::new(&device, &pool).unwrap();
    let packet = ready(source.recv_packet()).unwrap();
    let header = *b"head";
    let sink = Sink {
        pool: &pool,
        header: &header,
        payload_address: device.address.load(Ordering::Relaxed),
        writes: AtomicUsize::new(0),
        fail: AtomicUsize::new(1),
    };
    let (packet, result) = ready(crate::send_framed_packet(&sink, &header, packet, &[]));
    assert!(matches!(result, Err(Error::Disconnected)));
    assert_eq!(packet.as_ref(), b"abc");
    assert_eq!(packet.as_ref().as_ptr() as usize, sink.payload_address);
    assert!(pool.try_borrow().is_err());
    sink.fail.store(0, Ordering::Relaxed);
    let (packet, result) = ready(crate::send_framed_packet(&sink, &header, packet, &[]));
    assert_eq!(result.unwrap(), 7);
    assert_eq!(packet.as_ref(), b"abc");
    assert_eq!(packet.as_ref().as_ptr() as usize, sink.payload_address);
    assert_eq!(sink.writes.load(Ordering::Relaxed), 2);
    assert!(pool.try_borrow().is_err());
    drop(packet);
    let slot = pool.try_borrow().unwrap();
    assert_eq!(slot.as_ref().as_ptr() as usize, sink.payload_address);
}

#[test]
fn cancelling_framed_send_of_received_packet_releases_slot() {
    use crate::{AsyncPacketPartsSink, PacketParts};

    struct PendingSink {
        address: usize,
        calls: AtomicUsize,
    }

    impl AsyncPacketPartsSink for PendingSink {
        async fn send_parts(&self, parts: PacketParts<'_>) -> Result<usize> {
            assert_eq!(parts.part_count(), 2);
            let payload = parts.iter().nth(1).unwrap();
            assert_eq!(payload, b"abc");
            assert_eq!(payload.as_ptr() as usize, self.address);
            self.calls.fetch_add(1, Ordering::Relaxed);
            pending().await
        }
    }

    let pool = pool();
    let device = Device::new(0);
    let source = PooledPacketSource::new(&device, &pool).unwrap();
    let packet = ready(source.recv_packet()).unwrap();
    let sink = PendingSink {
        address: device.address.load(Ordering::Relaxed),
        calls: AtomicUsize::new(0),
    };
    let mut future = Box::pin(crate::send_framed_packet(&sink, b"head", packet, &[]));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert_eq!(sink.calls.load(Ordering::Relaxed), 1);
    assert!(pool.try_borrow().is_err());
    drop(future);
    let packet = ready(source.recv_packet()).unwrap();
    assert_eq!(packet.as_ref().as_ptr() as usize, sink.address);
    assert_eq!(packet.as_ref(), b"abc");
}

#[test]
fn rejects_empty_pool_configuration_with_specific_errors() {
    let device = Device::new(0);
    let empty_slot = MateriaPool::new(Layout::from_size_align(0, 64).unwrap(), 1).unwrap();
    let empty_pool = MateriaPool::new(Layout::from_size_align(64, 64).unwrap(), 0).unwrap();
    assert!(matches!(
        PooledPacketSource::new(&device, &empty_slot),
        Err(Error::EmptyPoolSlot)
    ));
    assert!(matches!(
        PooledPacketSource::new(&device, &empty_pool),
        Err(Error::EmptyPool)
    ));
    assert_eq!(device.calls.load(Ordering::Relaxed), 0);
}
