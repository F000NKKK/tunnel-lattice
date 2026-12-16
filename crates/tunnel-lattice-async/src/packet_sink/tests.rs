use super::*;
use crate::{Error, MateriaPacket, MateriaPool};
use std::{
    alloc::Layout,
    future::{Future, pending},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll, Waker},
};

fn ready<T>(future: impl Future<Output = T> + Send) -> T {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected immediate completion"),
    }
}

struct InspectSink {
    address: usize,
    header_address: usize,
    trailer_address: usize,
    calls: AtomicUsize,
    fail: bool,
}

impl AsyncPacketPartsSink for InspectSink {
    async fn send_parts(&self, parts: PacketParts<'_>) -> Result<usize> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        assert_eq!(parts.part_count(), 3);
        let mut ranges = parts.iter();
        let header = ranges.next().unwrap();
        assert_eq!(header, b"H");
        assert_eq!(header.as_ptr().addr(), self.header_address);
        let payload = ranges.next().unwrap();
        assert_eq!(payload, b"abc");
        assert_eq!(payload.as_ptr().addr(), self.address);
        let trailer = ranges.next().unwrap();
        assert_eq!(trailer, b"T");
        assert_eq!(trailer.as_ptr().addr(), self.trailer_address);
        assert!(ranges.next().is_none());
        if self.fail {
            Err(Error::Disconnected)
        } else {
            Ok(parts.byte_len())
        }
    }
}

#[test]
fn original_owner_and_ranges_survive_success_and_failure() {
    let header = *b"H";
    let trailer = *b"T";
    let mut packet = Box::<[u8]>::from(b"abc".as_slice());
    let address = packet.as_ptr().addr();
    for fail in [false, true] {
        let sink = InspectSink {
            address,
            header_address: header.as_ptr().addr(),
            trailer_address: trailer.as_ptr().addr(),
            calls: AtomicUsize::new(0),
            fail,
        };
        let (returned, result) = ready(send_framed_packet(&sink, &header, packet, &trailer));
        if fail {
            assert!(matches!(result, Err(Error::Disconnected)));
        } else {
            assert_eq!(result.unwrap(), 5);
        }
        assert_eq!(returned.as_ptr().addr(), address);
        assert_eq!(returned.as_ref(), b"abc");
        assert_eq!(sink.calls.load(Ordering::Relaxed), 1);
        packet = returned;
    }
}

struct CountSink(AtomicUsize);

impl AsyncPacketPartsSink for CountSink {
    async fn send_parts(&self, parts: PacketParts<'_>) -> Result<usize> {
        self.0.fetch_add(1, Ordering::Relaxed);
        assert_eq!(parts.part_count(), 1);
        assert_eq!(parts.iter().next(), Some(b"x".as_slice()));
        Ok(parts.byte_len())
    }
}

#[test]
fn empty_packet_is_rejected_before_io_and_empty_framing_is_allowed() {
    let sink = CountSink(AtomicUsize::new(0));
    let empty: [u8; 0] = [];
    let (owner, result) = ready(send_framed_packet(&sink, &[], empty, &[]));
    assert_eq!(owner, empty);
    assert!(matches!(result, Err(Error::InvalidState)));
    assert_eq!(sink.0.load(Ordering::Relaxed), 0);
    let (owner, result) = ready(send_framed_packet(&sink, &[], *b"x", &[]));
    assert_eq!(result.unwrap(), 1);
    assert_eq!(owner, *b"x");
    assert_eq!(sink.0.load(Ordering::Relaxed), 1);
}

struct PendingSink<'a> {
    pool: &'a MateriaPool,
    dropped: &'a AtomicBool,
    address: usize,
}

struct NativeBorrow<'a> {
    pool: &'a MateriaPool,
    dropped: &'a AtomicBool,
}

impl Drop for NativeBorrow<'_> {
    fn drop(&mut self) {
        // The native borrowing operation is destroyed before the owner can
        // return to the slab. The only slot must still be unavailable.
        assert!(self.pool.try_acquire().is_err());
        self.dropped.store(true, Ordering::Relaxed);
    }
}

impl AsyncPacketPartsSink for PendingSink<'_> {
    async fn send_parts(&self, parts: PacketParts<'_>) -> Result<usize> {
        let _borrow = NativeBorrow {
            pool: self.pool,
            dropped: self.dropped,
        };
        let payload = parts.iter().nth(1).unwrap();
        assert_eq!(payload, b"abc");
        assert_eq!(payload.as_ptr().addr(), self.address);
        pending().await
    }
}

#[test]
fn cancelling_native_borrow_reclaims_the_original_materia_slot() {
    let pool = MateriaPool::new(Layout::from_size_align(64, 64).unwrap(), 1).unwrap();
    let mut lease = pool.try_acquire().unwrap();
    lease.as_mut()[4..7].copy_from_slice(b"abc");
    let mut packet = MateriaPacket::new(lease);
    packet.retain(4..7).unwrap();
    let address = packet.as_ref().as_ptr().addr();
    let dropped = AtomicBool::new(false);
    let sink = PendingSink {
        pool: &pool,
        dropped: &dropped,
        address,
    };
    {
        let mut future = std::pin::pin!(send_framed_packet(&sink, b"H", packet, b"T"));
        assert!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert!(!dropped.load(Ordering::Relaxed));
        assert!(pool.try_acquire().is_err());
    }
    assert!(dropped.load(Ordering::Relaxed));
    let lease = pool.try_acquire().unwrap();
    assert_eq!(lease.as_ref()[4..7].as_ptr().addr(), address);
}

#[test]
fn rejects_inconsistent_native_counts_without_retrying_or_losing_owner() {
    struct IncorrectCount {
        count: usize,
        calls: AtomicUsize,
    }

    impl AsyncPacketPartsSink for IncorrectCount {
        async fn send_parts(&self, parts: PacketParts<'_>) -> Result<usize> {
            assert_eq!(parts.byte_len(), 5);
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.count)
        }
    }

    let mut packet = Box::<[u8]>::from(b"abc".as_slice());
    let address = packet.as_ptr().addr();
    for count in [0, 4, 6, usize::MAX] {
        let sink = IncorrectCount {
            count,
            calls: AtomicUsize::new(0),
        };
        let (returned, result) = ready(send_framed_packet(&sink, b"H", packet, b"T"));
        assert!(matches!(
            result,
            Err(Error::InvalidSendCount { expected: 5, actual }) if actual == count
        ));
        assert_eq!(sink.calls.load(Ordering::Relaxed), 1);
        assert_eq!(returned.as_ptr().addr(), address);
        assert_eq!(returned.as_ref(), b"abc");
        packet = returned;
    }
}
