//! Native Linux TUN benchmark: one bounded packet stream per direction,
//! with each device registered on its own Async Lattice worker.

#[cfg(target_os = "linux")]
mod platform {
    use std::num::NonZeroUsize;
    use std::sync::mpsc::{Sender, channel};

    use async_lattice::{executor::TaskSpawner, native::ThreadPool};
    use futures_util::StreamExt;
    use tunnel_lattice::{
        AsyncPacketSink, DeviceConfig, DeviceKind, Handle, LinuxBackend, LinuxDevice, PacketStream,
        Tunnel,
    };

    use tunnel_lattice_bench_forwarder::cli::{Args, SkipCounter, fatal, ready};

    static SKIPPED: SkipCounter = SkipCounter::new();

    struct ExitSignal(Sender<()>);

    impl Drop for ExitSignal {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    async fn forward(
        mut packets: PacketStream,
        dst: Handle<LinuxDevice>,
        direction: &str,
        signal: ExitSignal,
    ) {
        let _signal = signal;
        while let Some(item) = packets.next().await {
            match item {
                Ok(packet) => {
                    let (packet, result) = dst.send_packet(packet).await;
                    let len = packet.len();
                    drop(packet);
                    match result {
                        Ok(n) if n == len => {}
                        Ok(_) => fatal(direction, "short TUN packet write"),
                        Err(error) => fatal(direction, error),
                    }
                }
                Err(tunnel_lattice::Error::BufferTooSmall) => {
                    SKIPPED.record(direction);
                }
                Err(error) => fatal(direction, error),
            }
        }
        fatal(direction, "packet stream ended")
    }

    pub fn run() {
        let args = Args::from_env_or_exit();
        if args.offload || args.threads.is_some_and(|count| count != 2) {
            fatal(
                "native benchmark",
                "requires two workers and does not support --offload",
            );
        }
        let pool = ThreadPool::new(NonZeroUsize::new(2).unwrap())
            .unwrap_or_else(|error| fatal("start native workers", error));
        let pool_handle = pool.handle();
        let [left, right] = [(); 2].map(|()| {
            pool_handle
                .next_worker()
                .unwrap_or_else(|| fatal("native worker", "not available"))
        });
        let open = |name: &str, reactor| {
            let dev = Tunnel::<LinuxBackend>::with_reactor(reactor)
                .open(
                    DeviceConfig::new(DeviceKind::Tun)
                        .with_name(name)
                        .with_mtu(u32::from(args.mtu)),
                )
                .unwrap_or_else(|error| fatal(name, error));
            let size = dev
                .snapshot()
                .unwrap_or_else(|error| fatal(name, error))
                .recv_buffer_len();
            let packets = dev
                .packet_stream(size)
                .unwrap_or_else(|error| fatal(name, error));
            (dev, packets)
        };
        let (dev1, from1) = open(&args.iface1, left.reactor().clone());
        let (dev2, from2) = open(&args.iface2, right.reactor().clone());
        let (tx, rx) = channel();
        left.spawn_task(forward(from1, dev2, "1->2", ExitSignal(tx.clone())));
        right.spawn_task(forward(from2, dev1, "2->1", ExitSignal(tx)));
        ready(&args);
        let _ = rx.recv();
        fatal("native benchmark", "a forwarding task stopped unexpectedly");
    }
}

#[cfg(target_os = "linux")]
fn main() {
    platform::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    tunnel_lattice_bench_forwarder::cli::linux_only("tl-async-native")
}
