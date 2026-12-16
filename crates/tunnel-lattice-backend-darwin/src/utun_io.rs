//! Preserve packet boundaries on the utun descriptor; async never changes fd flags.

use std::{
    io::{self, IoSlice, IoSliceMut},
    os::fd::{AsRawFd, BorrowedFd},
};

use crate::utun_frame::{BufferTooSmall, address_family, valid_family};

fn retry_interrupted(mut op: impl FnMut() -> libc::ssize_t) -> io::Result<usize> {
    loop {
        let n = op();
        if n >= 0 {
            return Ok(n as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn read(fd: BorrowedFd<'_>, out: &mut [u8], nowait: bool) -> io::Result<usize> {
    let mut family = [0; 4];
    let mut sentinel = [0; 1];
    let mut slices = [
        IoSliceMut::new(&mut family),
        IoSliceMut::new(out),
        IoSliceMut::new(&mut sentinel),
    ];
    let n = retry_interrupted(|| {
        // SAFETY: slices are live writable buffers with iovec layout.
        unsafe {
            if nowait {
                let mut msg: libc::msghdr = std::mem::zeroed();
                msg.msg_iov = slices.as_mut_ptr().cast();
                msg.msg_iovlen = 3;
                libc::recvmsg(fd.as_raw_fd(), &mut msg, libc::MSG_DONTWAIT)
            } else {
                libc::readv(fd.as_raw_fd(), slices.as_mut_ptr().cast(), 3)
            }
        }
    })?;
    if n > out.len() + 4 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, BufferTooSmall));
    }
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "utun channel closed",
        ));
    }
    if n <= 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty or truncated utun frame",
        ));
    }
    if !valid_family(family, &out[..n - 4]) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "utun address family mismatch",
        ));
    }
    Ok(n - 4)
}

pub(crate) fn write(fd: BorrowedFd<'_>, packet: &[u8], nowait: bool) -> io::Result<usize> {
    let family = address_family(packet)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid IP packet"))?
        .to_be_bytes();
    let mut slices = [IoSlice::new(&family), IoSlice::new(packet)];
    let n = retry_interrupted(|| {
        // SAFETY: both slices have iovec layout and the kernel only reads the buffers.
        unsafe {
            if nowait {
                let mut msg: libc::msghdr = std::mem::zeroed();
                msg.msg_iov = slices.as_mut_ptr().cast();
                msg.msg_iovlen = 2;
                libc::sendmsg(fd.as_raw_fd(), &msg, libc::MSG_DONTWAIT)
            } else {
                libc::writev(fd.as_raw_fd(), slices.as_ptr().cast(), 2)
            }
        }
    })?;
    if n != packet.len() + 4 {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "partial utun packet",
        ));
    }
    Ok(packet.len())
}

#[cfg(feature = "async")]
fn write_parts(
    fd: BorrowedFd<'_>,
    packet: tunnel_lattice_platform::PacketParts<'_>,
) -> io::Result<usize> {
    use tunnel_lattice_platform::MAX_PACKET_PARTS;

    let first = packet.iter().next().expect("validated nonempty packet");
    let family = address_family(first)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid IP packet"))?
        .to_be_bytes();
    let framed_len = packet
        .byte_len()
        .checked_add(family.len())
        .filter(|&len| len <= isize::MAX as usize)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut slices = [IoSlice::new(&[]); MAX_PACKET_PARTS + 1];
    slices[0] = IoSlice::new(&family);
    for (slot, part) in slices[1..].iter_mut().zip(packet.iter()) {
        *slot = IoSlice::new(part);
    }
    let n = retry_interrupted(|| {
        // SAFETY: IoSlices have iovec layout, all initialized ranges
        // remain readable until the synchronous sendmsg returns.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = slices.as_mut_ptr().cast();
            msg.msg_iovlen = (packet.part_count() + 1) as _;
            libc::sendmsg(fd.as_raw_fd(), &msg, libc::MSG_DONTWAIT)
        }
    })?;
    if n != framed_len {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(packet.byte_len())
}

#[cfg(feature = "async")]
use async_lattice::{
    native::Reactor,
    readiness::{Interest, ReadySource},
};

/// Duplicate a descriptor only when waiting; dropping a pending operation does not
/// close the device or keep another operation's registration alive.
#[cfg(feature = "async")]
pub(crate) struct AsyncQueue(Reactor);

#[cfg(feature = "async")]
impl AsyncQueue {
    pub(crate) fn new(reactor: Reactor) -> Self {
        Self(reactor)
    }

    async fn attempt(
        &self,
        fd: BorrowedFd<'_>,
        interest: Interest,
        mut op: impl FnMut() -> io::Result<usize> + Send,
    ) -> io::Result<usize> {
        match op() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            result => return result,
        }
        let registration = self.0.register(fd.try_clone_to_owned()?)?;
        loop {
            match op() {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            registration.ready(interest).await?;
        }
    }

    pub(crate) async fn recv(&self, fd: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<usize> {
        self.attempt(fd, Interest::Read, || read(fd, buf, true))
            .await
    }

    pub(crate) async fn send(&self, fd: BorrowedFd<'_>, packet: &[u8]) -> io::Result<usize> {
        self.attempt(fd, Interest::Write, || write(fd, packet, true))
            .await
    }

    pub(crate) async fn send_parts(
        &self,
        fd: BorrowedFd<'_>,
        packet: tunnel_lattice_platform::PacketParts<'_>,
    ) -> io::Result<usize> {
        self.attempt(fd, Interest::Write, || write_parts(fd, packet))
            .await
    }
}

#[cfg(all(test, feature = "async"))]
mod tests {
    use super::*;
    use std::{
        future::{Future, poll_fn},
        os::{fd::AsFd, unix::net::UnixDatagram},
        task::{Context, Poll, Waker},
        time::{Duration, Instant},
    };

    const V4: [u8; 20] = [
        0x45, 0, 0, 20, 0, 0, 0, 0, 64, 17, 0, 0, 127, 0, 0, 1, 127, 0, 0, 1,
    ];
    const V6: [u8; 40] = [
        0x60, 0, 0, 0, 0, 0, 59, 64, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
    ];

    fn drive<T>(queue: &AsyncQueue, future: impl Future<Output = T>) -> T {
        queue
            .0
            .block_on_until(Instant::now() + Duration::from_secs(3), future)
            .unwrap()
    }

    fn assert_blocking(sock: &UnixDatagram) {
        // SAFETY: F_GETFL only reads flags on this live descriptor.
        let flags = unsafe { libc::fcntl(sock.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(flags & libc::O_NONBLOCK, 0);
    }

    #[test]
    fn scatter_send_prepends_one_family_and_preserves_packet_boundaries() {
        use tunnel_lattice_platform::PacketParts;

        let (local, peer) = UnixDatagram::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let queue = AsyncQueue::new(Reactor::new().unwrap());
        for packet in [V4.as_slice(), V6.as_slice()] {
            let ranges = [&[][..], &packet[..1], &packet[1..7], &packet[7..]];
            let parts = PacketParts::new(&ranges).unwrap();
            assert_eq!(
                drive(&queue, queue.send_parts(local.as_fd(), parts)).unwrap(),
                packet.len()
            );
            let mut out = [0; 64];
            let n = peer.recv(&mut out).unwrap();
            assert_eq!(n, packet.len() + 4);
            assert_eq!(&out[..4], &address_family(packet).unwrap().to_be_bytes());
            assert_eq!(&out[4..n], packet);
            assert!(matches!(peer.recv(&mut out), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
        }
        let invalid: [&[u8]; 1] = [&[0x10]];
        let error = drive(
            &queue,
            queue.send_parts(local.as_fd(), PacketParts::new(&invalid).unwrap()),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_blocking(&local);
    }

    #[test]
    fn cancelled_read_cannot_consume_the_next_packet_or_change_flags() {
        let (local, peer) = UnixDatagram::pair().unwrap();
        let queue = AsyncQueue::new(Reactor::new().unwrap());
        let mut buf = [0; 40];
        {
            let mut first = std::pin::pin!(queue.recv(local.as_fd(), &mut buf));
            assert!(matches!(
                first.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
        }
        assert_blocking(&local);
        write(peer.as_fd(), &V4, false).unwrap();
        write(peer.as_fd(), &V6, false).unwrap();
        let n = drive(&queue, queue.recv(local.as_fd(), &mut buf)).unwrap();
        assert_eq!(&buf[..n], V4);
        let n = drive(&queue, queue.recv(local.as_fd(), &mut buf)).unwrap();
        assert_eq!(&buf[..n], V6);
        assert_blocking(&local);
    }

    #[test]
    fn the_registered_read_wakes_only_after_the_peer_sends() {
        let (local, peer) = UnixDatagram::pair().unwrap();
        let queue = AsyncQueue::new(Reactor::new().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            rx.recv_timeout(Duration::from_secs(3)).unwrap();
            write(peer.as_fd(), &V4, false).unwrap();
        });
        let mut buf = [0; 40];
        let mut tx = Some(tx);
        let mut waiting = std::pin::pin!(queue.recv(local.as_fd(), &mut buf));
        let n = drive(
            &queue,
            poll_fn(|cx| {
                let poll = waiting.as_mut().poll(cx);
                if poll.is_pending()
                    && let Some(tx) = tx.take()
                {
                    tx.send(()).unwrap();
                }
                poll
            }),
        )
        .unwrap();
        writer.join().unwrap();
        assert_eq!(n, V4.len());
        assert_blocking(&local);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cancelled_write_never_appends_to_the_full_queue() {
        let (local, peer) = UnixDatagram::pair().unwrap();
        let limit: libc::c_int = 8 * 1024;
        // SAFETY: this option changes only the test socket's buffer; limit is live.
        let result = unsafe {
            libc::setsockopt(
                local.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                std::ptr::from_ref(&limit).cast(),
                std::mem::size_of_val(&limit) as libc::socklen_t,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        let mut queued = 0;
        loop {
            match write(local.as_fd(), &V4, true) {
                Ok(n) => {
                    assert_eq!(n, V4.len());
                    queued += 1;
                    assert!(queued < 4096, "local test queue did not become full");
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill local queue: {error}"),
            }
        }
        assert!(queued > 0);
        let queue = AsyncQueue::new(Reactor::new().unwrap());
        {
            let mut pending = std::pin::pin!(queue.send(local.as_fd(), &V6));
            assert!(matches!(
                pending
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
        }
        let mut buf = [0; 40];
        for _ in 0..queued {
            let n = read(peer.as_fd(), &mut buf, true).unwrap();
            assert_eq!(&buf[..n], V4);
        }
        assert_eq!(
            read(peer.as_fd(), &mut buf, true).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            drive(&queue, queue.send(local.as_fd(), &V6)).unwrap(),
            V6.len()
        );
        let n = read(peer.as_fd(), &mut buf, true).unwrap();
        assert_eq!(&buf[..n], V6);
        assert_blocking(&local);
    }

    #[test]
    fn async_framing_keeps_oversize_and_invalid_packets_separate() {
        let (local, peer) = UnixDatagram::pair().unwrap();
        let queue = AsyncQueue::new(Reactor::new().unwrap());
        assert!(drive(&queue, queue.send(local.as_fd(), b"\x70not IP")).is_err());
        assert_eq!(
            drive(&queue, queue.send(local.as_fd(), &V6)).unwrap(),
            V6.len()
        );
        let mut buf = [0; 40];
        let n = read(peer.as_fd(), &mut buf, false).unwrap();
        assert_eq!(&buf[..n], V6);

        write(peer.as_fd(), &V6, false).unwrap();
        write(peer.as_fd(), &V4, false).unwrap();
        let error = drive(&queue, queue.recv(local.as_fd(), &mut [0; 20])).unwrap_err();
        assert!(
            error
                .get_ref()
                .is_some_and(|source| source.is::<BufferTooSmall>())
        );
        let n = drive(&queue, queue.recv(local.as_fd(), &mut buf)).unwrap();
        assert_eq!(&buf[..n], V4);
    }
}
