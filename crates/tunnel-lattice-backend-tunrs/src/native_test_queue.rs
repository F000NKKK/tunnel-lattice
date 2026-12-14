//! Linux-only datagram fixture: native readiness without a real TUN device.

use std::{
    fs::File,
    future::Future,
    io,
    os::{fd::OwnedFd, unix::net::UnixDatagram},
    time::{Duration, Instant},
};

use async_lattice::{
    native::{Reactor, Registered},
    readiness::{Interest, ReadySource},
};

pub(crate) struct TestQueue {
    registration: Registered<File>,
    reactor: Reactor,
}

impl TestQueue {
    pub(crate) fn pair() -> (Self, UnixDatagram) {
        let (ours, peer) = UnixDatagram::pair().expect("create a datagram pair");
        ours.set_nonblocking(true)
            .expect("make the queue nonblocking");
        let reactor = Reactor::new().expect("create Async Lattice reactor");
        let fd: OwnedFd = ours.into();
        let registration = reactor
            .register(File::from(fd))
            .expect("register the queue");
        (
            Self {
                registration,
                reactor,
            },
            peer,
        )
    }

    pub(crate) fn file(&self) -> &File {
        self.registration.get_ref()
    }

    pub(crate) async fn readable(&self) -> io::Result<()> {
        self.registration.ready(Interest::Read).await
    }

    pub(crate) fn drive<T>(&self, future: impl Future<Output = T>) -> T {
        self.reactor
            .block_on_until(Instant::now() + Duration::from_secs(3), future)
            .expect("datagram fixture must complete within its local test deadline")
    }
}
