//! Native Ethernet packet I/O over Darwin BPF and a feth peer.

use std::{
    ffi::{CStr, CString},
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    sync::Mutex,
};

use crate::{
    bpf_frame::{FrameError, Frames},
    utun_frame::BufferTooSmall,
};

// XNU bsd/net/bpf.h. The supported macOS targets use a 32-byte ifreq.
const BIOCSBLEN: libc::c_ulong = 0xc004_4266;
const BIOCGBLEN: libc::c_ulong = 0x4004_4266;
const BIOCGDLT: libc::c_ulong = 0x4004_426a;
const BIOCSETIF: libc::c_ulong = 0x8020_426c;
const BIOCIMMEDIATE: libc::c_ulong = 0x8004_4270;
const BIOCSHDRCMPLT: libc::c_ulong = 0x8004_4275;
const BIOCSSEESENT: libc::c_ulong = 0x8004_4277;
const BIOCPROMISC: libc::c_ulong = 0x2000_4269;
const MAX_BUFFER: usize = 4 * 1024 * 1024;

fn open_descriptor() -> io::Result<OwnedFd> {
    for index in 0..1024 {
        let path = CString::new(format!("/dev/bpf{index}")).unwrap();
        // SAFETY: path is a valid C string; open creates a fresh descriptor.
        let raw = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw >= 0 {
            // SAFETY: the successful open transfers ownership.
            return Ok(unsafe { OwnedFd::from_raw_fd(raw) });
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EBUSY) {
            return Err(error);
        }
    }
    Err(io::Error::from_raw_os_error(libc::EBUSY))
}

fn ioctl_u32(fd: BorrowedFd<'_>, request: libc::c_ulong, value: &mut u32) -> io::Result<()> {
    // SAFETY: all callers use BPF ioctls accepting a pointer to a u_int.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request, value) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Pending {
    buffer: Vec<u8>,
    start: usize,
    end: usize,
}

impl Pending {
    fn next(&mut self, out: &mut [u8]) -> Option<io::Result<usize>> {
        let remaining = &self.buffer[self.start..self.end];
        let mut frames = Frames::new(remaining);
        let frame = frames.next()?;
        self.start = self.end - frames.remaining_len();
        Some(match frame {
            Ok(frame) if frame.len() < 14 => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short Ethernet frame",
            )),
            Ok(frame) if frame.len() > out.len() => {
                Err(io::Error::new(io::ErrorKind::InvalidData, BufferTooSmall))
            }
            Ok(frame) => {
                out[..frame.len()].copy_from_slice(frame);
                Ok(frame.len())
            }
            Err(FrameError::TruncatedCapture) => {
                Err(io::Error::new(io::ErrorKind::InvalidData, BufferTooSmall))
            }
            Err(FrameError::Malformed) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed BPF record",
            )),
        })
    }
}

/// Owns the descriptor and all unconsumed records from a native read.
pub(crate) struct Bpf {
    fd: OwnedFd,
    pending: Mutex<Pending>,
    #[cfg(feature = "async")]
    readers: std::sync::Arc<async_lattice::runtime::semaphore::Semaphore>,
}

impl Bpf {
    pub(crate) fn bind(name: &CStr) -> io::Result<Self> {
        if name.to_bytes().is_empty() || name.to_bytes().len() >= libc::IFNAMSIZ {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let fd = open_descriptor()?;
        let mut size = 256 * 1024;
        ioctl_u32(fd.as_fd(), BIOCSBLEN, &mut size)?;
        // SAFETY: ifreq is zero-initializable; the interface name fits.
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        for (dst, src) in request.ifr_name.iter_mut().zip(name.to_bytes()) {
            *dst = *src as libc::c_char;
        }
        // SAFETY: request points to the live ifreq with a terminated name.
        if unsafe { libc::ioctl(fd.as_raw_fd(), BIOCSETIF, &request) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut dlt = 0;
        ioctl_u32(fd.as_fd(), BIOCGDLT, &mut dlt)?;
        if dlt != 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "BPF is not Ethernet",
            ));
        }
        ioctl_u32(fd.as_fd(), BIOCIMMEDIATE, &mut 1)?;
        ioctl_u32(fd.as_fd(), BIOCSHDRCMPLT, &mut 1)?;
        ioctl_u32(fd.as_fd(), BIOCSSEESENT, &mut 0)?;
        // SAFETY: BIOCPROMISC accepts no argument and fd is bound to the peer.
        if unsafe { libc::ioctl(fd.as_raw_fd(), BIOCPROMISC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        ioctl_u32(fd.as_fd(), BIOCGBLEN, &mut size)?;
        let size = size as usize;
        if !(65536..=MAX_BUFFER).contains(&size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BPF buffer size",
            ));
        }
        Ok(Self {
            fd,
            pending: Mutex::new(Pending {
                buffer: vec![0; size],
                start: 0,
                end: 0,
            }),
            #[cfg(feature = "async")]
            readers: async_lattice::runtime::semaphore::Semaphore::new(1),
        })
    }

    pub(crate) fn try_recv(&self, out: &mut [u8]) -> io::Result<usize> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(result) = pending.next(out) {
            return result;
        }
        // SAFETY: buffer is writable, and all reads are serialized.
        let n = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                pending.buffer.as_mut_ptr().cast(),
                pending.buffer.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        pending.start = 0;
        pending.end = n as usize;
        pending
            .next(out)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty BPF read"))?
    }

    pub(crate) fn try_send(&self, frame: &[u8]) -> io::Result<usize> {
        if !(14..=65535).contains(&frame.len()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // SAFETY: frame remains readable for the complete native write.
        let n = unsafe { libc::write(self.fd.as_raw_fd(), frame.as_ptr().cast(), frame.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n as usize != frame.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(frame.len())
    }

    #[cfg(feature = "async")]
    fn try_send_parts(
        &self,
        packet: tunnel_lattice_platform::PacketParts<'_>,
    ) -> io::Result<usize> {
        use std::io::IoSlice;
        use tunnel_lattice_platform::MAX_PACKET_PARTS;

        if !(14..=65535).contains(&packet.byte_len()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut iov = [IoSlice::new(&[]); MAX_PACKET_PARTS];
        for (slot, part) in iov.iter_mut().zip(packet.iter()) {
            *slot = IoSlice::new(part);
        }
        loop {
            // SAFETY: the initialized iovec descriptors and all borrowed
            // ranges remain live throughout this synchronous native write.
            let n = unsafe {
                libc::writev(
                    self.fd.as_raw_fd(),
                    iov.as_ptr().cast(),
                    packet.part_count() as libc::c_int,
                )
            };
            if n >= 0 {
                return if n as usize == packet.byte_len() {
                    Ok(packet.byte_len())
                } else {
                    Err(io::ErrorKind::WriteZero.into())
                };
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// Blocking packet API over the same nonblocking descriptor. No fd
    /// mode changes and no recursive driving of an application's reactor.
    fn blocking(
        &self,
        events: libc::c_short,
        mut op: impl FnMut() -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            match op() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            let mut poll = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events,
                revents: 0,
            };
            // SAFETY: poll is a writable pollfd for the live owned fd.
            if unsafe { libc::poll(&mut poll, 1, -1) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    pub(crate) fn recv_blocking(&self, out: &mut [u8]) -> io::Result<usize> {
        #[cfg(feature = "async")]
        let _reader = loop {
            use async_lattice::runtime::semaphore::TryAcquireError;
            match self.readers.try_acquire() {
                Ok(permit) => break permit,
                Err(TryAcquireError::Closed) => return Err(io::ErrorKind::BrokenPipe.into()),
                Err(TryAcquireError::NoPermits) => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        };
        // In the sync-only build, multiple callers can poll the fd. Bound
        // their wait so one reader's batched capture cannot strand another.
        #[cfg(not(feature = "async"))]
        loop {
            match self.try_recv(out) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                result => return result,
            }
        }
        #[cfg(feature = "async")]
        self.blocking(libc::POLLIN, || self.try_recv(out))
    }

    pub(crate) fn send_blocking(&self, frame: &[u8]) -> io::Result<usize> {
        self.blocking(libc::POLLOUT, || self.try_send(frame))
    }

    #[cfg(feature = "async")]
    async fn attempt(
        &self,
        reactor: &async_lattice::native::Reactor,
        interest: async_lattice::readiness::Interest,
        mut op: impl FnMut() -> io::Result<usize> + Send,
    ) -> io::Result<usize> {
        use async_lattice::readiness::ReadySource;

        match op() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            result => return result,
        }
        let registration = reactor.register(self.fd.try_clone()?)?;
        loop {
            match op() {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            registration.ready(interest).await?;
        }
    }

    #[cfg(feature = "async")]
    pub(crate) async fn recv(
        &self,
        reactor: &async_lattice::native::Reactor,
        out: &mut [u8],
    ) -> io::Result<usize> {
        // One reader owns native readiness. A read may move multiple
        // records to the user-space buffer, making the fd no longer ready;
        // queued readers must inspect that buffer before parking on kqueue.
        let _reader = self.readers.acquire().await.map_err(io::Error::other)?;
        self.attempt(reactor, async_lattice::readiness::Interest::Read, || {
            self.try_recv(out)
        })
        .await
    }

    #[cfg(feature = "async")]
    pub(crate) async fn send(
        &self,
        reactor: &async_lattice::native::Reactor,
        frame: &[u8],
    ) -> io::Result<usize> {
        self.attempt(reactor, async_lattice::readiness::Interest::Write, || {
            self.try_send(frame)
        })
        .await
    }

    #[cfg(feature = "async")]
    pub(crate) async fn send_parts(
        &self,
        reactor: &async_lattice::native::Reactor,
        packet: tunnel_lattice_platform::PacketParts<'_>,
    ) -> io::Result<usize> {
        self.attempt(reactor, async_lattice::readiness::Interest::Write, || {
            self.try_send_parts(packet)
        })
        .await
    }
}

#[cfg(all(test, feature = "async"))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "opens a real feth pair and BPF descriptors; requires macOS privileges"]
    fn real_feth_bpf_transfers_frames_without_echo() {
        let pair = crate::feth::FethPair::create().unwrap();
        let left = Bpf::bind(pair.device_name()).unwrap();
        let right = Bpf::bind(pair.peer_name()).unwrap();
        crate::observe::set_up(pair.device_name().to_str().unwrap(), true).unwrap();
        crate::observe::set_up(pair.peer_name().to_str().unwrap(), true).unwrap();

        let reactor = async_lattice::native::Reactor::new().unwrap();
        let mut frame = [0; 60];
        frame[..6].fill(0xff);
        frame[6..12].copy_from_slice(&[2, 1, 2, 3, 4, 5]);
        frame[12..14].copy_from_slice(&[0x88, 0xb5]);
        frame[14..].fill(0xa5);
        let deadline = Instant::now() + Duration::from_secs(3);
        reactor
            .block_on_until(deadline, async {
                let parts: [&[u8]; 4] = [&frame[..3], &[], &frame[3..14], &frame[14..]];
                let packet = tunnel_lattice_platform::PacketParts::new(&parts).unwrap();
                assert_eq!(
                    left.send_parts(&reactor, packet).await.unwrap(),
                    frame.len()
                );
                let mut out = [0; 2048];
                loop {
                    let n = right.recv(&reactor, &mut out).await.unwrap();
                    if out[..n] == frame {
                        break;
                    }
                }
                // Incoming traffic from our peer must not include our own
                // outbound frame. Ignore unrelated kernel startup traffic.
                let no_echo = async {
                    loop {
                        let n = left.recv(&reactor, &mut out).await.unwrap();
                        assert_ne!(&out[..n], &frame);
                    }
                };
                let result = async_lattice::runtime::timer::timeout_with_future(
                    reactor.sleep_until(Instant::now() + Duration::from_millis(100)),
                    no_echo,
                )
                .await;
                assert!(matches!(
                    result,
                    Err(async_lattice::runtime::timer::TimeoutError::Elapsed)
                ));
                frame[14..].fill(0x5a);
                right.send(&reactor, &frame).await.unwrap();
                loop {
                    let n = left.recv(&reactor, &mut out).await.unwrap();
                    if out[..n] == frame {
                        break;
                    }
                }
            })
            .unwrap();
    }
}
