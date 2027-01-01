#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Independent cross-check of testvectors/hlc.json and lww.json (10 §10.2).

hlc: a from-scratch Python transcription of the now()/observe(m) pseudo-code of 05 §5.3,
     with the overflow rule (L.c == 0xFFFF -> next ms) and 48-bit ms.
lww: (hlc, origin) compared as (unsigned int, bytes), per 05 §5.4.

Standard library only. Run from anywhere: python3 testvectors/tools/crosscheck_sync.py
"""

import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
MAX_MS = (1 << 48) - 1


def split(v):
    return v >> 16, v & 0xFFFF


def join(ms, c):
    # the overflow rule: a counter beyond 0xFFFF moves to the next millisecond
    if c > 0xFFFF:
        ms, c = ms + 1, 0
    return (min(ms, MAX_MS) << 16) | c


def now(L, wall):
    pt = min(wall, MAX_MS)
    l_ms, l_c = split(L)
    if pt > l_ms:
        return join(pt, 0)
    return join(l_ms, l_c + 1)


def observe(L, m, wall):
    pt = min(wall, MAX_MS)
    l_ms, l_c = split(L)
    m_ms, m_c = split(m)
    ms = max(l_ms, m_ms, pt)
    if ms == l_ms == m_ms:
        c = max(l_c, m_c) + 1
    elif ms == l_ms:
        c = l_c + 1
    elif ms == m_ms:
        c = m_c + 1
    else:
        c = 0
    return join(ms, c)


def check_hlc():
    doc = json.loads((ROOT / "testvectors/hlc.json").read_text())
    bad = 0
    for v in doc["vectors"]:
        L = int(v["input"]["start"])
        got = []
        for step in v["input"]["steps"]:
            wall = int(step["wall_ms"])
            if step["op"] == "now":
                L = now(L, wall)
            elif step["op"] == "observe":
                L = observe(L, int(step["m"]), wall)
            else:
                raise ValueError(step["op"])
            got.append(str(L))
        if got != v["output"]["values"]:
            bad += 1
            print(f"hlc/{v['name']}: python {got} != vector {v['output']['values']}")
    print(f"hlc: {len(doc['vectors'])} vectors, {bad} mismatches")
    return bad


def check_lww():
    doc = json.loads((ROOT / "testvectors/lww.json").read_text())
    bad = 0
    for v in doc["vectors"]:
        key = lambda s: (int(s["hlc"]), bytes.fromhex(s["origin"]))  # noqa: E731
        a, b = key(v["input"]["a"]), key(v["input"]["b"])
        got = "a" if a > b else "b" if b > a else "equal"
        if got != v["output"]["newer"]:
            bad += 1
            print(f"lww/{v['name']}: python {got} != vector {v['output']['newer']}")
    print(f"lww: {len(doc['vectors'])} vectors, {bad} mismatches")
    return bad


if __name__ == "__main__":
    sys.exit(1 if check_hlc() + check_lww() else 0)
