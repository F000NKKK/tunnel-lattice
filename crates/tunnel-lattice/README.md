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
