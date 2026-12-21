# Tunnel Lattice architecture

See [architecture in Russian](ARCHITECTURE.ru.md) and [the crate map](index.md).

## Boundaries

Core errors, device models and provider contracts do not own an OS handle.
Platform depends only on Core and Cap Potentia Core; IP and Transport models
are forbidden from Platform. The separate `tunnel-lattice-offload` crate
owns protocol-aware virtio-net GSO/GRO and composes Platform backend rules
with canonical IP and Transport checksum/parsing primitives.
OS providers implement those contracts; the facade chooses a native provider
only when the corresponding feature is enabled. Its default feature set is
empty. Custom providers enter through `Tunnel::new`, not through a foreign
runtime adapter. Network addresses, routes and policies remain outside this
crate and can be configured through Net Lattice.

The root library, tests and build graph exclude tun-rs, Tokio and async-io.
The Cargo metadata policy reviews the manifest edges; CI also checks resolved
normal, build and test dependencies. `bench/forwarder` is an unpublished,
separate workspace. Only its raw comparison binaries use the reference
library and its original runtimes. The native benchmark graph stays isolated.
The resolved all-features architecture check enforces single published
Async/Materia 0.5.0 and Cap Potentia 0.1.0 package identities and one pinned
revision per Link, IP and Transport repository. Capability sets and provider
traits come from Cap Potentia; Tunnel owns only its domain flags and device
semantics.

## Native providers

- **Linux:** configure TUN/TAP through the control plane; register packet
  readiness with Async Lattice. The Linux backend owns stable interface
  identity and supports persistence, multiple independent hardware queues,
  and segmentation offload on TUN. Persistence can outlive a process;
  unpersisting removes the device after its last attached queue closes.
- **macOS:** utun carries IP packets; the feth/BPF pair carries Ethernet
  frames. Use the actual provider capability set rather than inferring
  Linux-only features from the platform-independent traits.
- **Windows:** the provider loads a caller-selected trusted Wintun DLL.
  It manages adapter and session ownership explicitly. The Async Lattice
  readiness source is cancelled before the Wintun handles it observes are
  destroyed. TAP-Windows is not part of this provider.

No provider starts an executor implicitly. Synchronous device control is
separate from asynchronous packet operations. Dropping async I/O does not
make readiness or registry ownership transferable across runtimes.

## Packet and resource ownership

A `Handle` clone shares one backend device and queue. A multi-queue handle,
when supported, owns a separate native queue. A packet stream holds its own
device reference and bounds in-flight receives through its packet pool. A
returned packet remains a view into an owned pool slot; dropping it returns
the slot. An async send borrows the caller's bytes. Packet operations keep
packet boundaries: a caller may use only received prefixes and must handle
short batch progress without resending the accepted prefix.

The native Wintun backend also exposes `WindowsDevice::recv_packet` (TL-A-14).
Its move-only `WindowsPacket` borrows the driver's ring bytes and retains
session ownership until release, even across threads or after device drop.
No staging allocation or payload copy is needed on this receive path. A
Down transition fails with `InvalidState` while a packet owns a ring slot;
release it before retrying. The existing generic packet stream still copies
from Wintun into its pool, and transmit uses the separate Wintun send ring.
Kernel/device copies and transmit are not covered by this guarantee.
`WindowsDevice::send_packet_parts` (TL-A-15) accepts ordered borrowed ranges
of one packet and validates their combined length before acquiring a TX
slot. The ranges are written directly to the native slot and committed
once, without a temporary contiguous user-space packet. Cancellation can
occur only before reservation. The source-to-TX-ring copy remains necessary;
this is not ownership transfer from RX to TX.

`AsyncPacketSource` (TL-A-16) exposes the concrete packet owner through an
associated type rather than forcing all providers into one allocation type.
A native Wintun handle returns `WindowsPacket`; a device wrapped with
`Handle::pooled_packet_source(&pool)` receives into an explicit Materia
0.5.0 slab lease and returns `Buffer<PoolLease>` with the valid range. The
adapter never copies packet bytes or starts workers. Pool exhaustion is
reported before I/O, and cancellation or error drops the lease. A live
returned owner retains its storage independently of the source. Provider
framing and offload copies remain separate concerns; the legacy stream
retains its existing pool and back-pressure policy.

The separate `AsyncPacketSink<B>` contract moves a concrete packet owner
into native asynchronous transmission and returns that same owner and the
result, including failure. It is implemented explicitly, not blanket
adapted from borrowed send. Readiness-based Linux and Darwin operations
access the bytes only during the syscall. Wintun waits before allocating a
native TX slot and copies the original range directly into that ring.
On cancellation, a readiness-only operation releases the owner immediately;
a completion-based implementation must retain its owner until native access
ends and may restrict the supported owner types. The facade forwards
ownership unchanged. No new runtime or memory dependency is required.

The explicit `AsyncPacketPartsSink` contract sends a single logical packet
from a validated `PacketParts` view of borrowed ranges. Construction rejects
an empty packet, more than 64 nonempty ranges and a total length exceeding
the signed native count. Device-specific limits still apply. The limit
bounds stack iovec storage; Linux uses writev, Darwin utun adds one
address-family iovec to sendmsg and BPF uses writev. Wintun writes the ranges
directly into its mandatory contiguous TX reservation. No provider flattens
the payload in user space or retries a partially accepted packet. The
readiness operation cannot access borrowed ranges after cancellation.
The platform crate owns these low-level contracts; the async adapter crate
re-exports them for packet-pool and stream users, and the facade forwards
them without imposing a dependency from providers to adapters.
The higher-level `send_framed_packet` adapter lives in `tunnel-lattice-async`:
it moves an opaque payload owner through a native scatter send alongside
borrowed header and trailer ranges, returning the identical owner even
on validation or native failure. The three descriptors live on the stack;
there is no concatenation or worker. On cancellation the borrowing native
future is destroyed before the owner can release its storage.

Native async paths should be preferred. The separate blocking adapter for a
caller-supplied synchronous provider uses a bounded worker and cannot
interrupt a provider blocked in a native receive by itself. That limitation
is not part of the native reactor path.

Linux offload support preserves the native virtio-net frame contract. Its
safe codec separates malformed input, unsupported parameters and buffer
capacity failures. Internet checksum arithmetic is reused directly from the
canonical IP Lattice model. The transmit coalescing classifier also uses
canonical borrowed IPv4/IPv6 and TCP/UDP views; Tunnel retains the stricter
virtio-net framing, split and coalescing policy. The engine is tested with injected I/O before real
TUN integration tests. No benchmark claim transfers from an older provider
or another mode without matched workload and measured output.

## Verification

Run the architecture checker, core tests, workspace tests and clippy. The
CI host matrix separately checks native provider behavior, and the privileged
jobs preserve Linux device cleanup and cross-process persistence, Darwin
utun/TAP, and native Wintun lifecycle and traffic. Cross-compilation and
mock-device tests are not evidence of privileged traffic on a real host.
