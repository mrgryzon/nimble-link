# Fuzzing

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer) targets for everything that
parses untrusted input or holds protocol state. This crate is **not** a member of the
root Cargo workspace: it needs nightly and has its own `Cargo.lock`, so stable `cargo` commands
and `--locked` checks at the root never see it. The dev container has the tools
(`cargo-fuzz` 0.13.2, a nightly toolchain with `rust-src` and `llvm-tools`).

## Run

All targets, one after another: `fuzz/run-all.sh` (60 s each), or `fuzz/run-all.sh 3600` for a longer
campaign. It stops at the first crash.

One target, from `fuzz/` (a `cargo-fuzz` quirk: pass `--target`, or it uses the triple it was built for, which
may be musl):

```sh
cd fuzz
T=x86_64-unknown-linux-gnu
cargo +nightly fuzz list
cargo +nightly fuzz build --target $T                     # all targets
cargo +nightly fuzz run --target $T frame_decoder corpus/frame_decoder seeds/frame_decoder \
    -- -max_total_time=60 -rss_limit_mb=2048
```

The first corpus directory (`corpus/<target>`, git-ignored) collects new inputs; `seeds/<target>`
is the committed seed corpus. Targets with `arbitrary`-structured input (`sync_offer`,
`disc_instance`, `pairing_sm`, `stream_rx`) have no seeds.

Reproduce and minimise a crash (artifacts land in `artifacts/<target>/`):

```sh
cargo +nightly fuzz run --target $T <target> artifacts/<target>/crash-...
cargo +nightly fuzz tmin --target $T <target> artifacts/<target>/crash-...
```

Coverage of a corpus: `cargo +nightly fuzz coverage --target $T <target> corpus/<target>`.

## Targets

| Target | Input | Checks |
|---|---|---|
| `frame_decoder` | `[cap selector][chunk seed][stream]` (caps 65536 / 4096 / 64) | no panic; buffered and allocated bytes never above the cap; chunking, `decode` and `decode_buf` give the same frames and error; errors are sticky; accepted frames re-encode to the consumed bytes |
| `control_reader` | `[chunk seed][stream]` | `Envelope` stream: framing + decode + `check`, structural validation of every body (`validate::*`), Debug and `kind()`, encode/decode round trip |
| `pair_reader` | same | `PairEnvelope` stream, pairing checks |
| `stream_header_reader` | same | `StreamHeader`, `stream_kind` |
| `messages_roundtrip` | `[message selector][body]` | every message of `proto/nibble/v1`: decode, re-encode, decode again is stable |
| `pairing_uri` | text | `PairingUri::parse` never panics; successes re-encode canonically, `generate` stays within 512 bytes and parses back |
| `sync_offer` | `arbitrary` struct | the receive path (`check_offer`, `check_data`) on arbitrary receiver state, and the engine driven by event sequences (policies, sessions, local copies of text and images, the image limit, taking and discarding held items, offers as spec or raw `ClipOffer` bytes, acks, requests, pull results, ticks): foreign or reflected offers are never applied, an applied item is newer and written once, a peer set to *ask* writes nothing until its item is taken, a *by hand* peer gets only what was sent by hand, every `SendOffer`/`ServePull` is an own item whose content came from a local copy and whose counter was persisted first |
| `disc_instance` | `arbitrary` struct | instance-name and tag parsing, `Resolver` with real tags (mangled: case, suffix, bit flips, cuts) and arbitrary announced addresses and prefixes: only configured peers match, results are bounded, distinct, local-scope, non-loopback, canonical |
| `cache_snapshot` | `[scope selector][json]` | address cache loaded from untrusted JSON: at most 8 distinct local-scope addresses per peer, unbound entries manual only, bounds hold after further updates, save and load are stable |
| `pairing_sm` | `arbitrary` struct | the pairing state machines of `nibble-core` (feature `sim`): one responder and four initiators (two honest, a wrong secret, an old link) over a network that delivers, drops, splices and injects frames, with time and cancels: no panic; R sends nothing but a generic `PairReject` before `mac_I` verified; `PairAccept` only for a valid `mac_I` under the current secret, each secret accepted once, one success per window; R stores only after `PairAccept` + `PairComplete`, I only after a genuine `PairAccept`; ≤ 2 connections; with the v1 policy no failure replaces `s` (and with the low-entropy policy as well) |
| `stream_rx` | `arbitrary` struct | the sans-I/O receiver of one incoming non-control stream (`nibble_transport::stream_rx`, 03 §3.7): a session context (pull negotiated or not, up to 8 outstanding pulls of text or images with skewed sizes, taken or not) and a stream (raw or well-formed header, slot content or junk, extra bytes, arbitrary chunking, FIN, reset or open): no panic; buffered bytes never above the header cap before the header and the expected size after; a completed pull only with a matching size and content hash |
| `fs_rx` | `[side][chunk seed][stream]` | `FS_RPC` streams (11 §11.9): the request to look into a shared folder (accepted only with names that cannot leave it) and the list that comes back (at most 10000 entries, all checked, complete only with an end) |

Adding a target: put the
harness in `src/` if it is more than a few lines, add `fuzz_targets/<name>.rs` (SPDX header,
`#![no_main]`, one `fuzz_target!`), add a `[[bin]]` entry to `Cargo.toml`, and, for byte-format targets, seeds to
`tools/make_seeds.py`.

## Seeds

`seeds/` holds small seed corpora derived from `testvectors/` (framing, messages, offers, pairing
URIs) plus a few hand-written cache snapshots. Regenerate with

```sh
python3 fuzz/tools/make_seeds.py
```

Generated corpora (`corpus/`), crashes (`artifacts/`) and coverage output are never committed.

## When

Fuzzing does not run on GitHub: it would use up the free Actions minutes. Run
`fuzz/run-all.sh` after changes to `crates/` code that parses input or holds protocol state, to
`proto/` or to `fuzz/`, and a longer campaign before a release. If a new nightly breaks the build,
set `FUZZ_TOOLCHAIN` to a dated one; `nightly-2026-12-05` is known to work.

## Conventions

- Never log or print clipboard content or hashes from a target (spec 07 §7.6); assertion messages
  carry no data.
- A finding is fixed in the crate it belongs to, with a regression unit test there; the fuzz
  input is not committed as a test.
