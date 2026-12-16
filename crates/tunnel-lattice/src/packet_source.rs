//! Ownership-first packet transfer at the generic device facade.

use crate::{
    AsyncPacketIo, AsyncPacketPartsSink, AsyncPacketSink, AsyncPacketSource, Handle, MateriaPool,
    PacketParts, PooledPacketSource, Result,
};

impl<D: AsyncPacketSource + Send> AsyncPacketSource for Handle<D> {
    type Packet = D::Packet;

    async fn recv_packet(&self) -> Result<Self::Packet> {
        self.device.recv_packet().await
    }
}

impl<D, B> AsyncPacketSink<B> for Handle<D>
where
    D: AsyncPacketSink<B> + Send,
    B: AsRef<[u8]> + Send,
{
    async fn send_packet(&self, packet: B) -> (B, Result<usize>) {
        self.device.send_packet(packet).await
    }
}

impl<D: AsyncPacketPartsSink + Send> AsyncPacketPartsSink for Handle<D> {
    async fn send_parts(&self, packet: PacketParts<'_>) -> Result<usize> {
        self.device.send_parts(packet).await
    }
}

impl<D: AsyncPacketIo + Sync> Handle<D> {
    /// Receives through an explicit caller-owned Materia pool. No implicit
    /// worker or allocation on exhaustion. For native driver-ring ownership,
    /// use `AsyncPacketSource::recv_packet` on a supporting handle instead.
    pub fn pooled_packet_source<'a>(
        &'a self,
        pool: &'a MateriaPool,
    ) -> Result<PooledPacketSource<'a, D>> {
        PooledPacketSource::new(&*self.device, pool)
    }
}

/// A TAP device read or Link Lattice frame validation failed.
#[cfg(feature = "ethernet")]
#[derive(Debug)]
pub enum EthernetReceiveError {
    /// This handle is not an Ethernet TAP device; it was not read.
    NotTap,
    /// The packet source failed before yielding a frame.
    Receive(crate::Error),
    /// Link Lattice rejected the received Ethernet bytes.
    Frame(link_lattice_ethernet::FrameError),
}

#[cfg(feature = "ethernet")]
impl std::fmt::Display for EthernetReceiveError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotTap => out.write_str("Ethernet frames require a TAP device"),
            Self::Receive(error) => std::fmt::Display::fmt(error, out),
            Self::Frame(error) => std::fmt::Display::fmt(error, out),
        }
    }
}

#[cfg(feature = "ethernet")]
impl std::error::Error for EthernetReceiveError {}

#[cfg(feature = "ethernet")]
impl<D: AsyncPacketIo + Sync> Handle<D> {
    /// Reads one TAP Ethernet frame into a caller-selected Materia slot.
    ///
    /// Link Lattice validates and takes the original owner without copying.
    /// The frame holds the slot until dropped or moved back into its owner.
    /// TUN handles are rejected before reserving storage or reading.
    pub async fn recv_pooled_ethernet(
        &self,
        pool: &MateriaPool,
    ) -> std::result::Result<crate::EthernetFrame<crate::MateriaPacket>, EthernetReceiveError> {
        if self.kind != crate::DeviceKind::Tap {
            return Err(EthernetReceiveError::NotTap);
        }
        let source = self
            .pooled_packet_source(pool)
            .map_err(EthernetReceiveError::Receive)?;
        let packet = source
            .recv_packet()
            .await
            .map_err(EthernetReceiveError::Receive)?;
        crate::EthernetFrame::from_owner(packet)
            .map_err(|(error, _)| EthernetReceiveError::Frame(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeviceKind, Error};
    use std::{
        alloc::Layout,
        future::Future,
        sync::Arc,
        task::{Context, Poll, Waker},
    };

    struct Mock;

    impl AsyncPacketSource for Mock {
        type Packet = [u8; 3];

        async fn recv_packet(&self) -> Result<Self::Packet> {
            Ok(*b"raw")
        }
    }

    impl AsyncPacketIo for Mock {
        async fn recv(&self, bytes: &mut [u8]) -> Result<usize> {
            bytes[..3].copy_from_slice(b"poo");
            Ok(3)
        }

        async fn send(&self, bytes: &[u8]) -> Result<usize> {
            Ok(bytes.len())
        }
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
    fn facade_preserves_native_owner_type_and_explicit_pool_policy() {
        let handle = Handle {
            device: Arc::new(Mock),
            kind: DeviceKind::Tun,
        };
        let native: [u8; 3] = ready(handle.recv_packet()).unwrap();
        assert_eq!(native, *b"raw");
        let pool = MateriaPool::new(Layout::from_size_align(64, 64).unwrap(), 1).unwrap();
        let source = handle.pooled_packet_source(&pool).unwrap();
        let packet = ready(source.recv_packet()).unwrap();
        assert_eq!(packet.as_ref(), b"poo");
        assert!(matches!(
            ready(source.recv_packet()),
            Err(Error::PoolExhausted)
        ));
        drop(packet);
        assert!(ready(source.recv_packet()).is_ok());
    }

    #[derive(Clone, Copy)]
    enum SendOutcome {
        Ready,
        Failure,
        Pending,
    }

    struct Sink {
        outcome: SendOutcome,
        address: std::sync::atomic::AtomicUsize,
    }

    impl<B: AsRef<[u8]> + Send> AsyncPacketSink<B> for Sink {
        async fn send_packet(&self, packet: B) -> (B, Result<usize>) {
            self.address.store(
                packet.as_ref().as_ptr().addr(),
                std::sync::atomic::Ordering::Relaxed,
            );
            let result = match self.outcome {
                SendOutcome::Ready => Ok(packet.as_ref().len()),
                SendOutcome::Failure => Err(Error::Disconnected),
                SendOutcome::Pending => std::future::pending().await,
            };
            (packet, result)
        }
    }

    impl AsyncPacketPartsSink for Sink {
        async fn send_parts(&self, packet: PacketParts<'_>) -> Result<usize> {
            self.address.store(
                packet.iter().next().unwrap().as_ptr().addr(),
                std::sync::atomic::Ordering::Relaxed,
            );
            Ok(packet.byte_len())
        }
    }

    #[test]
    fn facade_forwards_original_packet_ranges() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let header = [1, 2];
        let payload = [3, 4, 5];
        let slices: [&[u8]; 2] = [&header, &payload];
        let handle = Handle {
            device: Arc::new(Sink {
                outcome: SendOutcome::Ready,
                address: AtomicUsize::new(0),
            }),
            kind: DeviceKind::Tun,
        };
        assert_eq!(
            ready(handle.send_parts(PacketParts::new(&slices).unwrap())).unwrap(),
            5
        );
        assert_eq!(
            handle.device.address.load(Ordering::Relaxed),
            header.as_ptr().addr()
        );
    }

    #[test]
    fn owned_send_recovers_same_visible_slot_on_success_and_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pool = MateriaPool::new(Layout::from_size_align(64, 64).unwrap(), 1).unwrap();
        let mut lease = pool.try_acquire().unwrap();
        lease.as_mut()[4..7].copy_from_slice(b"raw");
        let mut packet = crate::MateriaPacket::new(lease);
        packet.retain(4..7).unwrap();
        let address = packet.as_ref().as_ptr().addr();

        for outcome in [SendOutcome::Ready, SendOutcome::Failure] {
            let handle = Handle {
                device: Arc::new(Sink {
                    outcome,
                    address: AtomicUsize::new(0),
                }),
                kind: DeviceKind::Tun,
            };
            let (returned, result) = ready(handle.send_packet(packet));
            match outcome {
                SendOutcome::Ready => assert_eq!(result.unwrap(), 3),
                SendOutcome::Failure => assert!(matches!(result, Err(Error::Disconnected))),
                SendOutcome::Pending => unreachable!(),
            }
            assert_eq!(handle.device.address.load(Ordering::Relaxed), address);
            assert_eq!(returned.as_ref().as_ptr().addr(), address);
            assert_eq!(returned.as_ref(), b"raw");
            assert_eq!(returned.range(), 4..7);
            assert!(pool.try_acquire().is_err());
            packet = returned;
        }
        drop(packet);
        assert!(pool.try_acquire().is_ok());
    }

    #[test]
    fn dropping_pending_owned_send_reclaims_the_original_slot() {
        use std::sync::atomic::AtomicUsize;

        let pool = MateriaPool::new(Layout::from_size_align(64, 64).unwrap(), 1).unwrap();
        let lease = pool.try_acquire().unwrap();
        let address = lease.as_ref().as_ptr();
        let handle = Handle {
            device: Arc::new(Sink {
                outcome: SendOutcome::Pending,
                address: AtomicUsize::new(0),
            }),
            kind: DeviceKind::Tun,
        };
        let mut pending = Box::pin(handle.send_packet(crate::MateriaPacket::new(lease)));
        assert!(
            pending
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert!(pool.try_acquire().is_err());
        drop(pending);
        let returned = pool.try_acquire().unwrap();
        assert_eq!(returned.as_ref().as_ptr(), address);
    }

    #[cfg(feature = "ethernet")]
    #[test]
    fn tap_frame_and_mac_borrow_the_original_pool_slot() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TapBytes {
            address: AtomicUsize,
            calls: AtomicUsize,
            short: bool,
        }
        impl AsyncPacketIo for TapBytes {
            async fn recv(&self, out: &mut [u8]) -> Result<usize> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.address.store(out.as_ptr().addr(), Ordering::Relaxed);
                let bytes = [0x02, 0, 0, 0, 0, 1, 0x02, 0, 0, 0, 0, 2, 8, 0, 0x45];
                let len = if self.short { 13 } else { bytes.len() };
                out[..len].copy_from_slice(&bytes[..len]);
                Ok(len)
            }
            async fn send(&self, bytes: &[u8]) -> Result<usize> {
                Ok(bytes.len())
            }
        }

        let pool = MateriaPool::new(Layout::from_size_align(64, 64).unwrap(), 1).unwrap();
        let make = |kind, short| Handle {
            device: Arc::new(TapBytes {
                address: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
                short,
            }),
            kind,
        };
        let tun = make(DeviceKind::Tun, false);
        assert!(matches!(
            ready(tun.recv_pooled_ethernet(&pool)),
            Err(EthernetReceiveError::NotTap)
        ));
        assert_eq!(tun.device.calls.load(Ordering::Relaxed), 0);
        let tap = make(DeviceKind::Tap, false);
        let frame = ready(tap.recv_pooled_ethernet(&pool)).unwrap();
        let base = tap.device.address.load(Ordering::Relaxed);
        let view = frame.view().unwrap();
        assert_eq!(view.destination_bytes().as_ptr().addr(), base);
        assert_eq!(view.source_bytes().as_ptr().addr(), base + 6);
        assert_eq!(view.payload().as_ptr().addr(), base + 14);
        assert_eq!(view.payload(), [0x45]);
        assert!(matches!(
            ready(tap.recv_pooled_ethernet(&pool)),
            Err(EthernetReceiveError::Receive(Error::PoolExhausted))
        ));
        let owner = frame.into_owner();
        assert_eq!(owner.as_ref().as_ptr().addr(), base);
        assert_eq!(tap.device.calls.load(Ordering::Relaxed), 1);
        drop(owner);
        let invalid = make(DeviceKind::Tap, true);
        assert!(matches!(
            ready(invalid.recv_pooled_ethernet(&pool)),
            Err(EthernetReceiveError::Frame(_))
        ));
        assert!(ready(tap.recv_pooled_ethernet(&pool)).is_ok());
    }
}
