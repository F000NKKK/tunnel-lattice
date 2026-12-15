//! Ownership-first packet sources at the generic device facade.

use crate::{AsyncPacketIo, AsyncPacketSource, Handle, MateriaPool, PooledPacketSource, Result};

impl<D: AsyncPacketSource + Send> AsyncPacketSource for Handle<D> {
    type Packet = D::Packet;

    async fn recv_packet(&self) -> Result<Self::Packet> {
        self.device.recv_packet().await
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
}
