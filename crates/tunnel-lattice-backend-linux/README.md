# Native Linux TUN/TAP provider

Uses `/dev/net/tun` for packet queues and rtnetlink for device control.
With the `async` feature, provide the application's Async Lattice reactor
through `LinuxBackend::with_reactor`. The control path is synchronous;
creating a provider does not open a device or start a worker.

The native provider handles persistence, multi-queue, MTU and
administrative-state mutation, TAP MAC addresses, and Linux TUN offload.
Use the capability flags on the opened device for per-device options.
Without the `async` feature, the provider exposes synchronous I/O.
Creating or configuring a device generally needs `CAP_NET_ADMIN`.

The `tunnel-lattice` facade exposes this provider through its `linux`
feature. Real-device tests are separate from the portable/mock tests.

With `async`, import `tunnel_lattice_platform::AsyncPacketSink` to send an
original storage owner and recover it on completion, even after an error.
The readiness loop reads its bytes only during the nonblocking write;
cancellation while waiting releases the owner and registration.
`AsyncPacketPartsSink::send_parts` uses a bounded stack iovec and writev
for one packet from multiple ranges; it does not concatenate them.
