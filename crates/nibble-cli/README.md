# nibble-cli

`nibble`: a development peer for Nibble Link. It runs a standalone `nibble-core` with a fake
clipboard (stdin/stdout), so the sync and pairing code can be exercised without a GUI or a
phone. It is a thin layer over the core API; there is no protocol logic here. It does not
control a running `nibbled` daemon.

## Two peers on one host

Each peer needs its own `--data-dir`. For loopback (no network, no mDNS) use the flags below;
on a real LAN drop `--no-mdns --bind --loopback-dev` and mDNS finds the peer.

```sh
A="nibble --data-dir /tmp/nb/a --name Alpha --no-mdns --bind 127.0.0.1 --loopback-dev"
B="nibble --data-dir /tmp/nb/b --name Beta --kind phone --no-mdns --bind 127.0.0.1 --loopback-dev"

# Terminal 1: open a pairing window. On a terminal it prints a QR code and the link.
$A pair show

# Terminal 2: pair with the link. `-` reads it from stdin, so it stays out of shell history.
$B pair -            # paste the link, press Enter, Ctrl-D

# Both sides print both short fingerprints. Check that the other side says "paired".
$A peers
$B peers --json

# Terminal 1 and 2: run both as fake clipboards.
$A run --stdin       # type a line: it is a local copy; received items are printed to stdout
$B run --stdin
```

In a script, `pair show` needs `--print-link` (the link is not printed to a pipe otherwise):

```sh
$A pair show --print-link --no-qr | { read -r link; echo "$link" | $B pair -; }
```

## Commands

| Command | What it does |
|---|---|
| `identity` | Device ID, full and short fingerprint, name, kind, port. |
| `pair show [--print-link] [--no-qr]` | Opens a pairing window (120 s), prints the link and a QR code, waits until paired, expired or Ctrl-C. |
| `pair <link>` / `pair -` | Pairs as initiator. Prints both short fingerprints, then "paired", or "paired on this side - check that the other device says paired". |
| `peers [--json]` | Name, kind, short fingerprint, device ID, state, last seen. Without `run`, the state is `offline` or `unconfirmed`; `connected` appears in `run` output. |
| `unpair <peer> [--wait N]` | Removes a peer: device ID, ID prefix or name prefix (case-insensitive; ambiguous input is refused). Waits up to N s (default 3) for a live session so the peer is told at once. |
| `share add <folder>` / `remove <folder>` / `list` | The folders that paired devices may look through. |
| `share with <peer> [on\|off]` | Whether this peer may do that (off at the start). |
| `browse <peer> [folder] [names]...` | Lists the shared folders of a peer, or one of them, or a folder below it (one name for each step down). |
| `copy-from <peer> <folder> <file>... [--in NAME]... [--save-files DIR]` | Copies files from there. `--in` names the folder below the shared one, one step each. |
| `run [--stdin \| --stdin-nul] [--manual ADDR]... [--peer PEER]` | Runs the core until Ctrl-C or SIGTERM. With `--stdin`, each stdin line is a local copy and each received item is printed as one line (line breaks in it appear as `\n`). `--stdin-nul` uses NUL-separated records in both directions, so multi-line text works. Status events go to stderr. |
| `diag [--wait N]` | Starts the core, waits N s, prints sessions, transport counters and recent errors. No content. |

Global options (also after the subcommand): `--data-dir`, `--name`, `--kind pc|phone`, `--port`,
`--bind <ip>`, `--no-mdns`, `--extra-local-prefix <cidr>` (repeatable, persisted),
`--loopback-dev`, `-v/-vv/-vvv`.

- `--kind phone` announces `DeviceKind::PHONE`, so a CLI peer can stand in for a phone.
- `--loopback-dev` keeps loopback addresses in the address cache so peers on 127.0.0.1 find
  each other after a restart. Development only.
- The data directory is locked: `identity`, `peers` and friends fail with exit code 3 while a
  `run` uses the same directory.

## The pairing link is a secret

It carries the single-use pairing secret (spec 02 section 2.1). `pair show` prints the link and QR
code to stdout only when stdout is a terminal, or with `--print-link`. It is never logged,
whatever `-v` says. Prefer `pair -` over `pair <link>`: an argument shows up in the process list
and the shell history. Peer names are untrusted: control and bidi-override characters are
stripped before they are printed.

## Logging

`-v` (info), `-vv` (debug), `-vvv` (trace) log to stderr, or set `RUST_LOG`. Core lines never
contain clipboard content, content hashes or links. At `-vv` and above, third-party crates
(quinn, rustls, mdns-sd) log too; they are not audited for this.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success; also a clean stop of `run` by Ctrl-C or SIGTERM. |
| 1 | Error (bad link, unknown peer, start failed, stdout closed). |
| 2 | Usage error. |
| 3 | The data directory is in use by another nibble process. |
| 4 | Pairing did not complete (expired, closed, rejected, unreachable, timeout). |
| 130 | `pair show` or `pair <link>` interrupted. A second Ctrl-C exits at once. |

## Tests

`cargo nextest run -p nibble-cli` spawns real `nibble` processes with temporary data directories
on loopback. They pair, sync both ways, print the latency (use `--no-capture` to see the
`LATENCY` line), and check `--kind phone`, `peers --json`, `unpair` and the link rules. The
offer rate limit (2/s, burst 10, spec 04) shapes the test: copies are paced at 5 per second in
total, alternating direction.
