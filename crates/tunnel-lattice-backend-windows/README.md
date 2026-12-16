# Native Windows backend

The development backend loads a caller-selected trusted Wintun DLL and
provides native TUN device lifecycle, observation, MTU and packet I/O. It
does not ship Wintun or tap-windows6; native Windows TAP is not implemented.

With the `async` feature, `WindowsDevice::recv_packet` returns a move-only
`WindowsPacket` implementing `AsRef<[u8]>`. It owns the receive ring slot
until dropped, retains the session, and can move between threads. There is
no staging allocation or payload copy in that receive path. Drop all ring
packets before requesting Down; the transition otherwise fails with
`Error::InvalidState`. Dropping the device itself cannot invalidate a live
packet. The driver releases the slot before the final session closes.

The existing `PacketIo` / `AsyncPacketIo` and generic packet stream remain
copying compatibility paths for Wintun. The native transmit ring still
requires a separate send allocation and copy. Use
`WindowsDevice::send_packet_parts(&[&header, payload])` to send one packet
from borrowed ranges, without flattening into a temporary buffer. The
combined length is checked before allocation; successful reservation is
followed by synchronous writes and one commit with no fallible callback or
await. Waiting for capacity is cancellable before reservation. Import `tunnel_lattice_platform::AsyncPacketSink` to move an original packet
owner into transmission and recover it on completion (including errors).
The portable `AsyncPacketPartsSink::send_parts` uses this same native
path from validated `PacketParts`; the inherent `send_packet_parts` API
remains unchanged. The required TX-ring copy remains. No end-to-end zero-copy or performance
guarantee is implied; privileged Windows tests remain required.
