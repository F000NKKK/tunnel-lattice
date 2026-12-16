# Contributing to Tunnel Lattice

Thank you for your interest in contributing to Tunnel Lattice.

## Project Status

Tunnel Lattice has published releases (see [CHANGELOG.md](CHANGELOG.md)) but
is still pre-1.0 — nothing in the public API is frozen. The most valuable
contributions right now are:

- Feedback on the crate architecture and API shape (see
  [ARCHITECTURE.md](ARCHITECTURE.md))
- Real-device reports for the native providers beyond the privileged CI jobs
- Documentation and tooling improvements

Please check open issues and discussions before starting significant work, to
avoid duplicated effort.

## Getting Started

1. Fork the repository and clone your fork.
2. Create a topic branch for your change.
3. Make your changes, following the conventions described below.
4. Open a pull request against `main` using the provided pull request template.

## Development Conventions

Tunnel Lattice follows standard Rust ecosystem conventions:

- Code must be formatted with `rustfmt`.
- Code must be free of `clippy` warnings.
- Public APIs must be documented.
- Changes must include appropriate tests.
- Every affected crate must retain a standalone crate-local README, and
  English/Russian project documentation must remain synchronized.
- Privileged network tests must be isolated, opt-in, and restore changed state.
- `tunnel-lattice-model` and `tunnel-lattice-platform` hold the rules every
  backend shares behind their non-default `backend` (and, for platform,
  `offload`) features. Test them with
  `cargo test -p tunnel-lattice-model -p tunnel-lattice-platform --all-features`
  or run the entire root suite with `cargo test --workspace --all-features`.
  The separate forwarder requires one benchmark feature per invocation.
- Changes to the packet receive path should report before/after numbers
  from `cargo bench -p tunnel-lattice-async` and keep
  `crates/tunnel-lattice-async/tests/alloc_count.rs` passing.
- Changes to `crates/tunnel-lattice-async/src/pool.rs`, which holds all of
  that crate's `unsafe` code, should pass
  `cargo +nightly miri test -p tunnel-lattice-async --lib pool`. CI runs
  this as a non-blocking job, alongside focused `packet_sink` and
  platform `packet_parts` checks. The non-blocking offload Miri suite runs
  separately in three shards: the two deterministic fuzz tests and every
  remaining test. The complete local command is
  `cargo +nightly miri test -p tunnel-lattice-platform --features offload`.
- Commit messages should be clear and descriptive.

## Benchmarks

Packet-buffer benches run on mock devices and need no privileges:

`cargo bench -p tunnel-lattice-async`

Use the [standalone forwarding benchmark](bench/forwarder/README.md) for
real-device comparison against raw tun-rs. The comparison workspace is
excluded from the root workspace and from releases.

## Reporting Issues

Please use the issue templates under `.github/ISSUE_TEMPLATE/` when filing
bug reports or feature requests. Include as much context as possible.

## Security Issues

Do not report security vulnerabilities through public GitHub issues. See
[SECURITY.md](SECURITY.md) for the responsible disclosure process.

## Code of Conduct

By participating in this project, you agree to abide by the
[Code of Conduct](CODE_OF_CONDUCT.md).

## License

By contributing to Tunnel Lattice, you agree that your contributions will be licensed
under the [Mozilla Public License 2.0](LICENSE).
