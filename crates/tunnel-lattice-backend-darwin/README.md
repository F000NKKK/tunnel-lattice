# Native Darwin backend

The macOS provider opens automatically named `utun` TUN interfaces and
`feth`/BPF TAP interfaces. Requested interface names, Linux persistence and
multi-queue are not supported. Opening devices and changing their state can
require privileges. Enable the `macos` feature of the Tunnel Lattice facade,
or construct `DarwinBackend` directly.

With the `async` feature, provide the application's Async Lattice reactor
through `DarwinBackend::with_reactor`. Native readiness does not spawn a
worker. Import `tunnel_lattice_platform::AsyncPacketSink` to move an original
packet owner into transmission and receive that owner on completion, even
on failure. The utun address-family header is sent with the original packet
using scatter/gather; BPF writes the original frame. No intermediate packet
copy is required for these sends. `AsyncPacketPartsSink::send_parts` sends
multiple borrowed ranges in one operation: sendmsg with a separate utun
family range, or writev over BPF for TAP. Device limits still apply.

Check capability flags for the selected device. Native CI and privileged
macOS tests verify the supported paths independently; no end-to-end
zero-copy or throughput guarantee is implied.
