# Tunnel Lattice

Native Rust TUN/TAP devices on the caller's Async Lattice 0.5.0 reactor.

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

The unreleased `AsyncPacketSource` contract also exposes native Wintun
ownership through the facade handle. For borrowed-I/O devices, explicitly
create a `MateriaPool` (the Mem Materia 0.5.0 slab) and use
`handle.pooled_packet_source(&pool)?.recv_packet().await`. Import
`AsyncPacketSource` for the method. Exhaustion returns `Error::PoolExhausted`
without consuming a packet. The returned `MateriaPacket` owns the original
slot and valid byte range. This adapter does not eliminate copies that
may occur inside a provider.

The optional `ethernet` feature adds `Handle::recv_pooled_ethernet` for TAP. Tunnel reads into the caller’s Materia slot and hands that owner to Link Lattice’s `EthernetFrame`; MAC and payload views borrow the original bytes. TUN is rejected before reading. This does not bypass the OS-to-buffer copy.

Use the unreleased `AsyncPacketSink` contract to transfer the same owner to
a native asynchronous sender:

```rust,ignore
use tunnel_lattice::{AsyncPacketSink, AsyncPacketSource};

let packet = device.pooled_packet_source(&pool)?.recv_packet().await?;
let (packet, result) = device.send_packet(packet).await;
result?;
drop(packet); // return the original slot
```

The original owner is returned on success or error; a dropped future
releases it only after native access ends. Native Linux/macOS sends borrow
the packet directly; Wintun still requires the separate TX ring copy.
No implicit payload assembly is introduced.

For one packet assembled from independently borrowed ranges, native providers
also implement `AsyncPacketPartsSink` (re-exported by `tunnel-lattice-async`):

```rust,ignore
use tunnel_lattice::{AsyncPacketPartsSink, PacketParts};

let ranges: [&[u8]; 2] = [&header, payload];
device.send_parts(PacketParts::new(&ranges)?).await?;
```

Up to 64 nonempty ranges are sent in one operation without user-space
concatenation. Wintun still copies directly into its mandatory TX ring.

To retain an owned payload while sending borrowed framing, use the
`tunnel-lattice-async` adapter (also exposed by the facade):

```rust,ignore
use tunnel_lattice::send_framed_packet;

let (packet, result) = send_framed_packet(&device, &header, packet, &[]).await;
result?;
drop(packet);
```

The packet owner is returned unchanged even when framing validation or
native transmission fails. This sends one complete device packet, not a
batch, and does not compute protocol headers or checksums.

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

Capability discovery uses Cap Potentia Core 0.1.0. Backend and device
implementations of `CapabilityProvider` declare `type Set = Capability`.
A feature report does not grant authorization or guarantee that opening a
particular device will succeed; the operation remains authoritative.

## Local checks and benchmarks

```sh
python3 scripts/check_architecture.py --self-test
python3 scripts/check_architecture.py
python3 scripts/check_architecture.py --resolved
cargo test --workspace --all-features
```

The packet-buffer microbenchmarks use mock devices. The
[standalone forwarder](bench/forwarder/README.md) is the privileged Linux
benchmark against raw tun-rs; it is not part of the library workspace.
