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
