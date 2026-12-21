# tunnel-lattice-offload

Protocol-aware, OS-independent virtio-net GSO/GRO codec and queue engine.

The codec splits received super-packets into IP packets, completes transport
checksums using canonical IP/Transport Lattice primitives and coalesces
same-flow packets for gather writes. The queue engine accepts reads, writes
and error policy from a backend and does not perform operating-system I/O.

`tunnel-lattice-offload` may depend on `tunnel-lattice-platform`'s generic
`backend` rules; **Platform never depends on any protocol model or offload
implementation**. Linux-specific errno mapping belongs in the native backend.

The `async` feature exposes `AsyncGatherWrite` and `send_batch_async`;
all codec and queue unit tests remain in this crate.
