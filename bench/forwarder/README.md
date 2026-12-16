# Standalone forwarding benchmark

This unpublished Linux workspace compares native Tunnel Lattice, driven by
Async Lattice, with raw tun-rs. The library graph contains none of the
comparison dependencies. Select one build feature at a time:

| Feature | Measured code |
| --- | --- |
| `native` | Native Tunnel Lattice and Async Lattice |
| `sync` | Raw blocking tun-rs |
| `tokio` | Raw tun-rs driven by Tokio |
| `async-io` | Raw tun-rs driven by async-io |

`variants.tsv` is the run matrix. The native two-worker entry is paired with
the raw Tokio two-worker entry. Raw segmentation-offload entries are not
used to claim native offload comparison; the native forwarder currently
measures the non-offload path. Its receive stream transfers each original
packet owner into the native `AsyncPacketSink`, checks the single write's
result and releases the returned owner; no packet staging buffer is added.

Build all modes unprivileged from the repository root:

```sh
scripts/bench-forward.sh build
```

The harness opens TUN devices and uses isolated namespaces to run iperf3.
Run it only on a dedicated Linux test host where you are authorized to
configure networking:

```sh
sudo scripts/bench-forward.sh run --reps 5 --duration 15 \
  --variants tunrs-async-tokio-2,tl-async-native-2 --out /tmp/tunnel-bench
scripts/bench-forward.sh report /tmp/tunnel-bench
```

The report uses receiver throughput, per-repetition ratios under the same run
conditions, CPU, RSS and retransmissions. Shared CI runners only build and
test the harness; previous benchmarks from the retired facade backend are
not measurements of the native provider.
