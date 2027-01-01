# nibble-testkit

Dev-only crate (`publish = false`): everything that needs several crates at once.

| Part | What |
|---|---|
| `src/vectors/` | Loads every `testvectors/*.json`, checks the file format (10 §10.1) and runs each vector through the real crate code. A file without a runner, or a runner without a file, fails `tests/vectors.rs`. |
| `src/harness.rs` | N in-process `nibble-core` peers on loopback (temp dirs, discovery off, `loopback_dev`), a fake clipboard per peer, `pair`, wait helpers, `restart_together`. |
| `src/raw.rs` | A scripted QUIC client (any identity) for malicious-peer tests. |
| `tests/two_peers.rs` | Pairing in every role/kind combination, both-way sync, reconnect after restart. |
| `tests/mesh.rs` | 3-peer full mesh, random copies on random nodes: no loops, echoes, duplicates, forwarding. |
| `tests/dial.rs` | Simultaneous dial at the core level, 25 rounds. |
| `tests/attacks.rs` | Wrong first message, unknown stream kind, floods, oversize frame, unpaired prober (for SR2). |
| `tests/large_text.rs` | 16 KiB to 1 MiB over the inline and pull paths. |
| `docker/run-netns.sh` | Three `nibble` CLI peers in containers on a dedicated docker network: pairing, mDNS-only sync, latency, restart and rediscovery. Not in CI. |

```sh
cargo nextest run -p nibble-testkit                  # the fast set (about a minute)
cargo test --release -p nibble-testkit --test mesh -- --ignored --nocapture random_copies_10k
crates/nibble-testkit/docker/run-netns.sh            # needs docker; see the header of the script
```

`NIBBLE_TESTKIT_SEED=<n>` reruns the mesh test with a given seed (it is printed).
