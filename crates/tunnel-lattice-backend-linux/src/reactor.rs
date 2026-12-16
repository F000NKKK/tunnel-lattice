//! Nonblocking packet readiness driven by the caller's Async Lattice reactor.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd},
};

use async_lattice::{
    native::Reactor,
    readiness::{Interest, ReadySource},
};
use tunnel_lattice_core::{Error, PlatformErrorCode, Result};
use tunnel_lattice_platform::{AsyncPacketPartsSink, PacketParts};

use crate::io::{self as packet_io, Attempt};

fn native_error(error: io::Error) -> Error {
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EPERM) => Error::PermissionDenied,
        Some(code) => Error::Platform(PlatformErrorCode::Linux(code)),
        None => Error::Platform(PlatformErrorCode::Unknown),
    }
}

/// Queue adapter. Each operation that has to wait owns its own registration.
/// A ready operation performs no duplication or registration. Distinct
/// pending readers and writers can coexist; cancellation drops only its
/// own registration and never consumes a packet.
#[derive(Clone)]
pub(crate) struct Queue {
    reactor: Reactor,
}

impl std::fmt::Debug for Queue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Queue").finish_non_exhaustive()
    }
}

impl Queue {
    pub(crate) fn new(reactor: Reactor) -> Self {
        Self { reactor }
    }

    #[cfg(test)]
    pub(crate) fn driver(&self) -> &Reactor {
        &self.reactor
    }

    async fn attempt(
        &self,
        fd: BorrowedFd<'_>,
        interest: Interest,
        mut operation: impl FnMut(BorrowedFd<'_>) -> Attempt + Send,
    ) -> Result<usize> {
        if let Attempt::Ready(result) = operation(fd) {
            return result;
        }
        let owned = fd.try_clone_to_owned().map_err(native_error)?;
        let registration = self.reactor.register(owned).map_err(native_error)?;
        loop {
            // Retry before waiting: a packet may have arrived while cloning
            // the fd. Async Lattice uses level-triggered readiness.
            if let Attempt::Ready(result) = operation(registration.get_ref().as_fd()) {
                return result;
            }
            registration.ready(interest).await.map_err(native_error)?;
        }
    }

    pub(crate) async fn recv(&self, fd: BorrowedFd<'_>, buf: &mut [u8]) -> Result<usize> {
        self.attempt(fd, Interest::Read, |fd| packet_io::try_recv(fd, buf))
            .await
    }

    pub(crate) async fn send(&self, fd: BorrowedFd<'_>, buf: &[u8]) -> Result<usize> {
        self.attempt(fd, Interest::Write, |fd| packet_io::try_send(fd, buf))
            .await
    }

    async fn send_parts(&self, fd: BorrowedFd<'_>, packet: PacketParts<'_>) -> Result<usize> {
        self.attempt(fd, Interest::Write, |fd| {
            packet_io::try_send_parts(fd, packet)
        })
        .await
    }

    async fn send_owned<B: AsRef<[u8]> + Send>(
        &self,
        fd: BorrowedFd<'_>,
        packet: B,
    ) -> (B, Result<usize>) {
        let result = self.send(fd, packet.as_ref()).await;
        (packet, result)
    }
}

impl<B: AsRef<[u8]> + Send> tunnel_lattice_platform::AsyncPacketSink<B> for crate::LinuxDevice {
    async fn send_packet(&self, packet: B) -> (B, Result<usize>) {
        self.reactor.send_owned(self.queue.as_fd(), packet).await
    }
}

impl AsyncPacketPartsSink for crate::LinuxDevice {
    async fn send_parts(&self, packet: PacketParts<'_>) -> Result<usize> {
        self.reactor.send_parts(self.queue.as_fd(), packet).await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        os::unix::net::UnixDatagram,
        task::{Context, Poll, Waker},
        time::{Duration, Instant},
    };

    use super::*;

    fn pair() -> (UnixDatagram, UnixDatagram) {
        let (device, peer) = UnixDatagram::pair().unwrap();
        device.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        (device, peer)
    }

    #[test]
    fn cancelled_receive_keeps_packet_and_releases_registration() {
        let (device, peer) = pair();
        let queue = Queue::new(Reactor::new().unwrap());
        let mut first = [0; 8];
        {
            let mut receive = std::pin::pin!(queue.recv(device.as_fd(), &mut first));
            assert!(matches!(
                receive
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
        }
        let mut second = [0; 8];
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            peer.send(b"packet").unwrap();
        });
        let result = queue
            .driver()
            .block_on_until(
                Instant::now() + Duration::from_secs(2),
                queue.recv(device.as_fd(), &mut second),
            )
            .unwrap()
            .unwrap();
        writer.join().unwrap();
        assert_eq!(&second[..result], b"packet");
    }

    #[test]
    fn overflow_and_concurrent_waiters_preserve_packet_boundaries() {
        let (device, peer) = pair();
        let queue = Queue::new(Reactor::new().unwrap());
        peer.send(b"long").unwrap();
        let mut small = [0; 2];
        assert!(matches!(
            queue
                .driver()
                .block_on_until(
                    Instant::now() + Duration::from_secs(2),
                    queue.recv(device.as_fd(), &mut small)
                )
                .unwrap(),
            Err(Error::BufferTooSmall)
        ));
        let mut first = [0; 1];
        let mut second = [0; 1];
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            peer.send(b"a").unwrap();
            peer.send(b"b").unwrap();
        });
        let (a, b) = queue
            .driver()
            .block_on_until(Instant::now() + Duration::from_secs(2), async {
                async_lattice::join!(
                    queue.recv(device.as_fd(), &mut first),
                    queue.recv(device.as_fd(), &mut second)
                )
            })
            .unwrap();
        writer.join().unwrap();
        assert_eq!((a.unwrap(), b.unwrap()), (1, 1));
        let mut got = [first[0], second[0]];
        got.sort_unstable();
        assert_eq!(&got, b"ab");
    }

    #[test]
    fn cancelling_one_queue_leaves_another_queue_armed_on_the_same_reactor() {
        let (first, first_peer) = pair();
        let (second, second_peer) = pair();
        let queue = Queue::new(Reactor::new().unwrap());
        let other_queue = queue.clone();
        let mut first_buffer = [0; 8];
        let mut second_buffer = [0; 8];
        let deadline = Instant::now() + Duration::from_secs(2);
        queue
            .driver()
            .block_on_until(deadline, async {
                let mut second_read =
                    std::pin::pin!(other_queue.recv(second.as_fd(), &mut second_buffer));
                std::future::poll_fn(|cx| {
                    let mut first_read =
                        std::pin::pin!(queue.recv(first.as_fd(), &mut first_buffer));
                    assert!(first_read.as_mut().poll(cx).is_pending());
                    assert!(second_read.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                first_peer.send(b"kept").unwrap();
                second_peer.send(b"other").unwrap();
                assert_eq!(second_read.await.unwrap(), 5);
            })
            .unwrap();
        assert_eq!(&second_buffer[..5], b"other");
        assert_eq!(first_buffer, [0; 8]);
        let len = queue
            .driver()
            .block_on_until(deadline, queue.recv(first.as_fd(), &mut first_buffer))
            .unwrap()
            .unwrap();
        assert_eq!(&first_buffer[..len], b"kept");
    }

    #[test]
    fn scatter_send_is_one_datagram_and_preserves_every_range() {
        let (device, peer) = pair();
        let queue = Queue::new(Reactor::new().unwrap());
        let parts: [&[u8]; 4] = [b"head", b"", b"body", b"tail"];
        let packet = PacketParts::new(&parts).unwrap();
        let len = queue
            .driver()
            .block_on_until(
                Instant::now() + Duration::from_secs(2),
                queue.send_parts(device.as_fd(), packet),
            )
            .unwrap()
            .unwrap();
        assert_eq!(len, 12);
        let mut out = [0; 32];
        assert_eq!(peer.recv(&mut out).unwrap(), len);
        assert_eq!(&out[..len], b"headbodytail");
        assert!(matches!(peer.recv(&mut out), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    }

    #[test]
    fn owned_send_returns_original_allocation_on_success_and_native_error() {
        let (device, peer) = pair();
        let queue = Queue::new(Reactor::new().unwrap());
        let packet = Box::<[u8]>::from(b"packet".as_slice());
        let address = packet.as_ptr();
        let (packet, result) = queue
            .driver()
            .block_on_until(
                Instant::now() + Duration::from_secs(2),
                queue.send_owned(device.as_fd(), packet),
            )
            .unwrap();
        assert_eq!(result.unwrap(), 6);
        assert_eq!(packet.as_ptr(), address);
        let mut buf = [0; 6];
        assert_eq!(peer.recv(&mut buf).unwrap(), 6);
        assert_eq!(&buf, b"packet");

        drop(peer);
        let (packet, result) = queue
            .driver()
            .block_on_until(
                Instant::now() + Duration::from_secs(2),
                queue.send_owned(device.as_fd(), packet),
            )
            .unwrap();
        assert!(result.is_err());
        assert_eq!(packet.as_ptr(), address);
        assert_eq!(packet.as_ref(), b"packet");
    }

    #[test]
    fn cancelled_full_queue_send_does_not_enqueue_packet() {
        let (device, peer) = pair();
        let queue = Queue::new(Reactor::new().unwrap());
        let mut count = 0;
        loop {
            match device.send(b"old") {
                Ok(3) => count += 1,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                other => panic!("unexpected queue result: {other:?}"),
            }
            assert!(count < 10_000);
        }
        let result = queue.driver().block_on_until(
            Instant::now() + Duration::from_millis(20),
            queue.send(device.as_fd(), b"new"),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        // A pending owner must stay live and be reclaimed on cancellation.
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        struct Tracked(Arc<AtomicUsize>);
        impl AsRef<[u8]> for Tracked {
            fn as_ref(&self) -> &[u8] {
                b"new"
            }
        }
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let mut pending = Box::pin(queue.send_owned(device.as_fd(), Tracked(Arc::clone(&drops))));
        assert!(
            pending
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(pending);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        let parts: [&[u8]; 2] = [b"n", b"ew"];
        let packet = PacketParts::new(&parts).unwrap();
        {
            let mut pending = std::pin::pin!(queue.send_parts(device.as_fd(), packet));
            assert!(
                pending
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }

        let mut buf = [0; 3];
        for _ in 0..count {
            assert_eq!(peer.recv(&mut buf).unwrap(), 3);
            assert_eq!(&buf, b"old");
        }
        assert!(matches!(peer.recv(&mut buf), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        assert_eq!(
            queue
                .driver()
                .block_on_until(
                    Instant::now() + Duration::from_secs(2),
                    queue.send_parts(device.as_fd(), packet),
                )
                .unwrap()
                .unwrap(),
            3
        );
        assert_eq!(peer.recv(&mut buf).unwrap(), 3);
        assert_eq!(&buf, b"new");
    }
}
