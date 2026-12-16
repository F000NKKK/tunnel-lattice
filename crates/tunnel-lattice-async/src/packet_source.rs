//! Explicit Materia-backed packet source over borrowed native I/O.

use async_lattice::io::validate_io_count;
pub use mem_materia::native::SlabPool as MateriaPool;
use mem_materia::{
    Buffer,
    native::{PoolError, PoolLease},
};
use tunnel_lattice_core::{Error, Result};
use tunnel_lattice_platform::{AsyncPacketIo, AsyncPacketSource};

/// A packet retaining the original independent Materia slot and its valid range.
pub type MateriaPacket = Buffer<PoolLease>;

/// A packet source borrowing an existing device and caller-selected pool.
/// Each receive moves one lease into the returned packet. The packet can
/// outlive this adapter and the pool handle, and can move between threads.
/// No worker, internal packet allocation, or fallback pool is created.
pub struct PooledPacketSource<'a, D: ?Sized> {
    device: &'a D,
    pool: &'a MateriaPool,
}

impl<'a, D: ?Sized> PooledPacketSource<'a, D> {
    /// Selects initialized packet storage. The caller sizes each slot for
    /// the device's maximum received frame (including Ethernet for TAP).
    /// Rejects an empty slot or a pool without capacity.
    pub fn new(device: &'a D, pool: &'a MateriaPool) -> Result<Self> {
        pool.validate_nonempty().map_err(map_pool_error)?;
        Ok(Self { device, pool })
    }
}

impl<D: AsyncPacketIo + Sync + ?Sized> AsyncPacketSource for PooledPacketSource<'_, D> {
    type Packet = MateriaPacket;

    /// Reserves a slot before touching the device. Exhaustion is explicit
    /// and never reads a packet; retry after releasing an existing owner.
    /// The backend receives into the original lease. Cancellation and I/O
    /// errors release it; a nonconforming length is rejected.
    async fn recv_packet(&self) -> Result<Self::Packet> {
        let mut lease = self.pool.try_acquire().map_err(map_pool_error)?;
        let capacity = lease.as_mut().len();
        let len = self.device.recv(lease.as_mut()).await?;
        let len = validate_io_count(capacity, len).map_err(|error| Error::InvalidReceiveCount {
            capacity: error.limit,
            actual: error.actual,
        })?;
        let mut packet = Buffer::new(lease);
        packet.retain(0..len).map_err(|_| Error::BufferTooSmall)?;
        Ok(packet)
    }
}

fn map_pool_error(error: PoolError) -> Error {
    match error {
        PoolError::EmptySlot => Error::EmptyPoolSlot,
        PoolError::EmptyPool => Error::EmptyPool,
        PoolError::Exhausted => Error::PoolExhausted,
        PoolError::InvalidLayout | PoolError::Allocation | PoolError::LayoutMismatch => {
            Error::InvalidState
        }
    }
}

#[cfg(test)]
mod tests;
