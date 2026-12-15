# Tunnel Lattice

Native Rust TUN/TAP devices on the caller's Async Lattice reactor.

| Feature | Native provider | Scope |
| --- | --- | --- |
| `linux` | Linux TUN/TAP | Named interfaces, persistence, multi-queue and Linux TUN segmentation offload |
| `macos` | utun and feth/BPF | Automatically named TUN and TAP; no Linux persistence or multi-queue |
| `windows` | Wintun | TUN; supply a trusted Wintun DLL. Native Windows TAP is not available. |

The concrete Windows backend's `WindowsDevice::recv_packet` returns a
move-only `WindowsPacket` retaining the driver receive slot. Borrow its
bytes directly; release before bringing the device Down. This is native
receive ownership, not a guarantee of zero-copy transmit or generic streams.
`send_packet_parts` avoids a temporary contiguous packet by writing borrowed
ranges directly into one driver TX slot; the native ring copy remains.

There is no default backend. Enable the feature for the target OS, or
construct `Tunnel::new` with your own implementation of the platform
traits. `tun-rs`, Tokio and async-io are not library dependencies; the
unpublished benchmark workspace uses them only for comparison.

On Linux or macOS, supply a reactor owned by the application:

```rust,ignore
let runtime = async_lattice::native::Runtime::new()?;
let tunnel = tunnel_lattice::Tunnel::with_reactor(runtime.handle().reactor().clone());
let device = tunnel.open(tunnel_lattice::DeviceConfig::new(tunnel_lattice::DeviceKind::Tun))?;
```

On Windows use `WindowsBackend::with_reactor` with the trusted DLL and
the application reactor, then wrap it with `Tunnel::new`. Creating a
provider does not open a device, start a worker or run a scheduler.

Opening or modifying native interfaces requires OS permissions. Assign
interface addresses and routes through Net Lattice. Use the async packet
methods on an executor thread and the blocking methods only on ordinary
threads. Consult [architecture](ARCHITECTURE.md) for packet and ownership
contracts.

## Local checks and benchmarks

```sh
python3 scripts/check_architecture.py --self-test
python3 scripts/check_architecture.py
cargo test --workspace --all-features
```

The packet-buffer microbenchmarks use mock devices. The
[standalone forwarder](bench/forwarder/README.md) is the privileged Linux
benchmark against raw tun-rs; it is not part of the library workspace.
