#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Independent cross-check of testvectors/framing.json and messages.json (10 §10.2).

framing:  a from-scratch Python decoder of `varint(len) || body` with the cap rule of 03 §3.6.
messages: `protoc --encode` (C++ protobuf) on a text-format rendering of each value_json must give
          encoding_pb; `protoc --decode` must reject the decode_failed vectors and accept the rest,
          and positive decode vectors must re-encode to the same bytes as their value_json.

Standard library only, plus `protoc` on PATH. Run from anywhere: python3 testvectors/tools/crosscheck.py
"""

import base64
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
PROTO_FILES = sorted(str(p.relative_to(ROOT / "proto")) for p in (ROOT / "proto/nibble/v1").glob("*.proto"))

# --- framing ---------------------------------------------------------------------------------


def frame_decode(cap, data, fin):
    frames, i = [], 0
    while True:
        start = i
        value, shift = 0, 0
        while True:
            if i >= len(data):
                if fin and i > start:
                    return "truncated"
                return {"frames": frames, "rest": data[start:].hex()}
            b = data[i]
            i += 1
            value |= (b & 0x7F) << shift
            shift += 7
            if b & 0x80:
                # minimal encoding: the remaining groups add at least 2^shift
                if value + (1 << shift) > cap:
                    return "frame_too_large"
                continue
            if b == 0 and i - start > 1:
                return "non_minimal_varint"
            if value > cap:
                return "frame_too_large"
            break
        if i + value > len(data):
            if fin:
                return "truncated"
            return {"frames": frames, "rest": data[start:].hex()}
        frames.append(data[i : i + value].hex())
        i += value
        if i == len(data):
            return {"frames": frames, "rest": ""}


def check_framing():
    doc = json.loads((ROOT / "testvectors/framing.json").read_text())
    bad = 0
    for v in doc["vectors"]:
        inp = v["input"]
        got = frame_decode(inp["cap"], bytes.fromhex(inp["data"]), inp.get("fin", False))
        want = v.get("output", v.get("error"))
        if got != want:
            bad += 1
            print(f"framing/{v['name']}: python {got!r} != vector {want!r}")
    print(f"framing: {len(doc['vectors'])} vectors, {bad} mismatches")
    return bad


# --- messages --------------------------------------------------------------------------------

BYTES_FIELDS = {"origin", "contentHash", "hash", "inlineData", "discKey", "mac", "share",
                "offerId"}
MAP_FIELDS = {"params"}
ENUM_RE = re.compile(r"^[A-Z][A-Z0-9_]*$")


def snake(name):
    return re.sub(r"([A-Z])", lambda m: "_" + m.group(1).lower(), name)


def octal(b):
    return "".join("\\%03o" % x for x in b)


def scalar(key, value):
    if key in BYTES_FIELDS:
        return '"' + octal(base64.b64decode(value)) + '"'
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, str):
        if re.fullmatch(r"-?[0-9]+", value):  # 64-bit integers are JSON strings
            return value
        if ENUM_RE.match(value) and key in {"kind", "status", "code", "reason", "sensitivity", "source"}:
            return value
        return '"' + octal(value.encode("utf-8")) + '"'
    raise TypeError(f"{key}: {value!r}")


def to_text(obj):
    out = []
    for key, value in obj.items():
        field = snake(key)
        if key in MAP_FIELDS:
            for k, v in value.items():
                out.append(f'{field} {{ key: "{octal(k.encode())}" value: "{octal(v.encode())}" }}')
        elif isinstance(value, dict):
            out.append(f"{field} {{ {to_text(value)} }}")
        elif isinstance(value, list):
            for item in value:
                out.append(f"{field} {{ {to_text(item)} }}" if isinstance(item, dict) else f"{field}: {scalar(key, item)}")
        else:
            out.append(f"{field}: {scalar(key, value)}")
    return " ".join(out)


def protoc(mode, message, data):
    return subprocess.run(
        ["protoc", f"--{mode}={message}", "-I", str(ROOT / "proto"), *PROTO_FILES],
        input=data,
        capture_output=True,
        cwd=ROOT,
    )


def drop_unknown(text):
    """Remove the unknown fields `protoc --decode` prints by number (`99: 1`, `40 { ... }`)."""
    out, skip = [], 0
    for line in text.splitlines():
        s = line.strip()
        if skip:
            skip += s.endswith("{") - (s == "}")
            continue
        if re.match(r"^[0-9]+ \{$", s):
            skip = 1
            continue
        if re.match(r"^[0-9]+: ", s):
            continue
        out.append(line)
    return "\n".join(out).encode()


def check_messages():
    doc = json.loads((ROOT / "testvectors/messages.json").read_text())
    bad = 0
    for v in doc["vectors"]:
        name, inp = v["name"], v["input"]
        msg = inp["message"]
        if "value_json" in inp:
            r = protoc("encode", msg, to_text(inp["value_json"]).encode())
            want = bytes.fromhex(v["output"]["encoding_pb"])
            if r.returncode != 0 or r.stdout != want:
                bad += 1
                print(f"messages/{name}: protoc --encode gave {r.stdout.hex()} {r.stderr.decode()!r}")
            continue
        data = bytes.fromhex(inp["encoding_pb"])
        r = protoc("decode", msg, data)
        if v.get("error") == "decode_failed":
            if r.returncode == 0:
                bad += 1
                print(f"messages/{name}: protoc --decode accepted it")
            continue
        if r.returncode != 0:
            bad += 1
            print(f"messages/{name}: protoc --decode failed: {r.stderr.decode()!r}")
            continue
        if "output" in v:
            # decode -> text -> encode drops unknown fields; compare with value_json's encoding.
            again = protoc("encode", msg, drop_unknown(r.stdout.decode()))
            want = protoc("encode", msg, to_text(v["output"]["value_json"]).encode())
            if again.returncode != 0 or want.returncode != 0 or again.stdout != want.stdout:
                bad += 1
                print(f"messages/{name}: decoded value differs from value_json ({again.stderr.decode()}{want.stderr.decode()})")
    print(f"messages: {len(doc['vectors'])} vectors, {bad} mismatches")
    return bad


if __name__ == "__main__":
    sys.exit(1 if check_framing() + check_messages() else 0)
