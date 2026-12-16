# Tunnel Lattice facade

Select `linux`, `macos` or `windows` to use a native TUN/TAP provider.
There is no default provider. Linux and macOS accept the application's
Async Lattice reactor through `Tunnel::with_reactor`; Windows requires
a trusted Wintun library and `Tunnel::new(WindowsBackend::with_reactor(...))`.
Windows TAP is not implemented. A caller can also pass a custom provider to
`Tunnel::new`.

Opening a tunnel and configuring its MTU can require OS privileges. Configure
addresses and routes separately with Net Lattice. Async packet I/O uses the
application's reactor; the facade starts no runtime.

See the [workspace documentation](https://github.com/F000NKKK/tunnel-lattice)
for the platform matrix, the native test commands and the standalone benchmarks.

The unreleased `AsyncPacketSource` trait is re-exported by the facade.
A supporting native handle returns its concrete packet owner; Wintun
returns `WindowsPacket`. For an explicit Materia-backed source, construct
`MateriaPool` and call `Handle::pooled_packet_source`. The resulting
`MateriaPacket` owns the received range in the original slot. Exhaustion
is reported before I/O, not hidden by a heap allocation. Existing
`PacketStream` remains available with its original back-pressure behavior.

Import `AsyncPacketSink` to use `handle.send_packet(packet).await` on a
supporting handle. The method moves the concrete owner and returns the
same `(packet, result)` on success and failure. Native Linux and macOS
borrow the original range during the write; Wintun copies directly to
its mandatory TX ring. No hidden staging buffer is introduced.

Use `AsyncPacketPartsSink` with `PacketParts::new(&ranges)?` and
`handle.send_parts(parts).await` to send one packet made of borrowed ranges.
The handle forwards the original descriptors to the native provider.
For borrowed framing plus an original owned payload, use
`send_framed_packet(&handle, header, packet, trailer).await`. It returns
`(packet, result)` even on error and requires the same explicit native sink.
