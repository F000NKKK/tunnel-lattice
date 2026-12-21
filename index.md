# Tunnel Lattice project index

| Crate | Ownership |
| --- | --- |
| `tunnel-lattice-core` | Portable errors and result contracts |
| `tunnel-lattice-model` | Device identity, configuration and observed state |
| `tunnel-lattice-platform` | Protocol-agnostic device traits, capabilities and backend rules |
| `tunnel-lattice-offload` | Protocol-aware virtio-net GSO/GRO codec and queue engine |
| `tunnel-lattice-async` | Packet pool, native asynchronous streams and the opt-in blocking bridge |
| `tunnel-lattice-backend-linux` | Linux TUN/TAP, queue and netlink control |
| `tunnel-lattice-backend-darwin` | utun and feth/BPF |
| `tunnel-lattice-backend-windows` | Native Wintun |
| `tunnel-lattice` | Facade; the application's reactor and selected native provider |

Use [the architecture](ARCHITECTURE.md) for boundaries and
[the README](README.md) for provider selection and commands.
The [forwarder benchmark](bench/forwarder/README.md) is a separate,
unpublished workspace; raw tun-rs is a comparison dependency only.

```sh
python3 scripts/check_architecture.py --self-test
python3 scripts/check_architecture.py
cargo test --workspace --all-features
```
