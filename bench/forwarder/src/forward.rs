//! Raw tun-rs async comparison binaries (not Tunnel Lattice providers).

use std::sync::Arc;

use tun_rs::{AsyncDevice, DeviceBuilder};

use crate::cli::{Args, fatal};
use crate::tunrs_offload::TunrsBatch;

/// Receive buffer of the raw tun-rs loops, as in tun-benchmark2.
const TUNRS_BUF_LEN: usize = 65536;

/// Opens both raw tun-rs devices with their addresses (`--ip1`/`--ip2`,
/// prefix 24), with offload if `--offload` was given. With Tokio this must
/// run inside the runtime.
pub fn open_tunrs(args: &Args) -> (Arc<AsyncDevice>, Arc<AsyncDevice>) {
    let open = |name: &str, ip| {
        let device = DeviceBuilder::new()
            .name(name)
            .ipv4(ip, 24, None)
            .mtu(args.mtu)
            .offload(args.offload)
            .build_async()
            .unwrap_or_else(|error| fatal(&format!("open {name}"), error));
        if args.offload {
            if !device.tcp_gso() {
                fatal(&format!("open {name}"), "offload requested but not enabled");
            }
            eprintln!("{name}: offload on, UDP GSO {}", device.udp_gso());
        }
        Arc::new(device)
    };
    (open(&args.iface1, args.ip1), open(&args.iface2, args.ip2))
}

/// Copies packets from `src` to `dst` until an error, which ends the
/// process. With `offload`, uses the batch loop ([`tunrs_offload`]).
pub async fn tunrs(src: Arc<AsyncDevice>, dst: Arc<AsyncDevice>, direction: &str, offload: bool) {
    if offload {
        return tunrs_offload(src, dst, direction).await;
    }
    let mut buf = vec![0u8; TUNRS_BUF_LEN];
    loop {
        let len = match src.recv(&mut buf).await {
            Ok(len) => len,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => fatal(&format!("{direction} recv"), error),
        };
        if let Err(error) = dst.send(&buf[..len]).await
            && error.kind() != std::io::ErrorKind::Interrupted
        {
            fatal(&format!("{direction} send"), error);
        }
    }
}

/// The tun-rs offload loop: `recv_multiple` splits one kernel frame into a
/// batch, `send_multiple` coalesces and writes it.
async fn tunrs_offload(src: Arc<AsyncDevice>, dst: Arc<AsyncDevice>, direction: &str) {
    let mtu = src
        .mtu()
        .unwrap_or_else(|error| fatal(&format!("{direction} mtu"), error));
    let mut batch = TunrsBatch::new(mtu);
    loop {
        let count = match src
            .recv_multiple(
                &mut batch.original,
                &mut batch.bufs,
                &mut batch.sizes,
                TunrsBatch::OFFSET,
            )
            .await
        {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => fatal(&format!("{direction} recv_multiple"), error),
        };
        batch.trim(count);
        if let Err(error) = dst
            .send_multiple(&mut batch.gro, &mut batch.bufs[..count], TunrsBatch::OFFSET)
            .await
            && error.kind() != std::io::ErrorKind::Interrupted
        {
            fatal(&format!("{direction} send_multiple"), error);
        }
        batch.restore(count);
    }
}

/// The Tokio runtime for `--threads`: `1` is a `current_thread` runtime,
/// `N` a multi-thread runtime with `N` workers, and unset Tokio's default
/// multi-thread runtime (one worker per CPU), as in tun-benchmark2.
#[cfg(feature = "tokio")]
pub fn tokio_runtime(threads: Option<usize>) -> tokio::runtime::Runtime {
    let mut builder = match threads {
        Some(1) => tokio::runtime::Builder::new_current_thread(),
        Some(workers) => {
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder.worker_threads(workers);
            builder
        }
        None => tokio::runtime::Builder::new_multi_thread(),
    };
    builder
        .enable_all()
        .build()
        .unwrap_or_else(|error| fatal("build the Tokio runtime", error))
}
