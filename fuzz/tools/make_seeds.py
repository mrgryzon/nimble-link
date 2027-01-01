#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Write the small seed corpora (fuzz/seeds/<target>/) from testvectors/*.json.

Usage: python3 fuzz/tools/make_seeds.py   (from anywhere; rewrites fuzz/seeds/)

Seeds follow the raw-byte conventions of the targets (see fuzz/src/lib.rs):
  frame_decoder           [cap selector][chunk seed][stream]
  control/pair/stream_header_reader   [chunk seed][stream]
  messages_roundtrip      [message selector = index in the sorted message list][body]
  pairing_uri             the URI text
  cache_snapshot          [scope selector][json]
sync_offer and disc_instance take `arbitrary`-structured input, which has no hand-written
seeds: libFuzzer builds its own corpus quickly for those.
"""
import hashlib
import json
import pathlib
import shutil

ROOT = pathlib.Path(__file__).resolve().parents[2]
VEC = ROOT / "testvectors"
OUT = ROOT / "fuzz" / "seeds"
CAPS = [65536, 4096, 64]
MESSAGES = sorted(
    [
        "Capability", "CapabilityUpdate", "ClipAck", "ClipItemId", "ClipOffer", "ClipRep",
        "ClipRequest", "DeviceInfoUpdate", "DiscoveryKeyUpdate", "Envelope", "Error",
        "FileAnswer", "FileCancel", "FileDone", "FileEntry", "FileOffer", "FileRequest", "Hello",
        "Limits", "PairAccept", "PairComplete", "PairEnvelope", "PairReject", "PairRequest",
        "Ping", "Pong", "StreamHeader", "Unpair",
    ]
)


def vectors(name):
    return json.loads((VEC / f"{name}.json").read_text())["vectors"]


def varint(n):
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def frame(body):
    return varint(len(body)) + body


seeds = {}


def add(target, data):
    seeds.setdefault(target, {})[hashlib.sha1(data).hexdigest()[:12]] = data


for v in vectors("framing"):
    data = bytes.fromhex(v["input"]["data"])
    cap = v["input"]["cap"]
    if cap in CAPS:
        add("frame_decoder", bytes([CAPS.index(cap), 0]) + data)
        add("frame_decoder", bytes([CAPS.index(cap), 7]) + data)
    for t in ("control_reader", "pair_reader", "stream_header_reader"):
        add(t, bytes([3]) + data)

by_msg = {"nibble.v1.Envelope": "control_reader", "nibble.v1.PairEnvelope": "pair_reader",
          "nibble.v1.StreamHeader": "stream_header_reader"}
for v in vectors("messages"):
    inp = v["input"]
    body = v.get("output", {}).get("encoding_pb")
    if body is None:
        body = inp.get("encoding_pb")
    if body is None or "message" not in inp:
        continue
    body = bytes.fromhex(body)
    short = inp["message"].removeprefix("nibble.v1.")
    add("messages_roundtrip", bytes([MESSAGES.index(short)]) + body)
    if inp["message"] in by_msg:
        t = by_msg[inp["message"]]
        add(t, bytes([0]) + frame(body))
        add(t, bytes([5]) + frame(body) + frame(body))

for v in vectors("offer-decision"):
    pb = bytes.fromhex(v["input"]["offer_pb"])
    add("messages_roundtrip", bytes([MESSAGES.index("ClipOffer")]) + pb)
    env = b"\xa2\x01" + varint(len(pb)) + pb  # Envelope.clip_offer = 20
    add("control_reader", bytes([2]) + frame(env))

for v in vectors("pairing-uri"):
    text = v["input"].get("uri_text")
    if text is not None and len(text) <= 600:
        add("pairing_uri", text.encode())

snap = {
    "version": 1,
    "peers": [
        ["aaaaaaaaaaaaaaaaaaaaaaaaaa", [
            {"addr": "192.168.1.20:50123", "source": "discovered", "added": 100,
             "last_success": 200, "last_failure": None},
            {"addr": "[fd00::1]:50123", "source": "manual", "added": 100,
             "last_success": None, "last_failure": 150},
            {"addr": "127.0.0.1:1", "source": "pairing", "added": 1,
             "last_success": None, "last_failure": None},
            {"addr": "8.8.8.8:53", "source": "learned", "added": 1,
             "last_success": 5, "last_failure": None},
        ]],
        ["bad id", []],
    ],
    "unbound": [
        {"addr": "10.0.0.7:4000", "source": "manual", "added": 1,
         "last_success": None, "last_failure": None},
        {"addr": "10.0.0.8:4000", "source": "discovered", "added": 1,
         "last_success": None, "last_failure": None},
    ],
}
dup = {"version": 1, "peers": [["aaaaaaaaaaaaaaaaaaaaaaaaaa", [
    {"addr": "10.1.1.1:9", "source": "learned", "added": 1, "last_success": None,
     "last_failure": None}] * 9]], "unbound": []}
for i, s in enumerate((snap, dup, {"version": 2, "peers": [], "unbound": []})):
    add("cache_snapshot", bytes([i]) + json.dumps(s).encode())

if OUT.exists():
    shutil.rmtree(OUT)
for target, files in seeds.items():
    d = OUT / target
    d.mkdir(parents=True)
    for name, data in files.items():
        (d / name).write_bytes(data)
    print(f"{target}: {len(files)} seeds, {sum(map(len, files.values()))} bytes")
