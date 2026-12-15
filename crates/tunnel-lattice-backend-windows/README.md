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
requires a separate send allocation and copy. No end-to-end zero-copy or
performance guarantee is implied. See TL-A-14 and TL-128 for scope and
verification; privileged Windows tests remain required.
