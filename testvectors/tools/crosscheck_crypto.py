#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Independent cross-check of the nibble-crypto vector files (10 §10.2).

device-id:    hashlib SHA-256 + base32, and a from-scratch RFC 8032 §5.1.3 point decoder with an
              [8]A small-order test (affine Edwards arithmetic in Python integers).
disc-tag:     hmac/hashlib HMAC-SHA256 over "nibble disc v1" || be64(epoch), base32 lowercase.
pairing-code: CPace (draft-irtf-cfrg-cpace-21) over a pure-Python ristretto255 (RFC 9496), hmac/hashlib
              for the MACs; both sides' keys are computed and compared.
pairing-mac:  hmac/hashlib HMAC-SHA256 over role || E || pk_R || pk_I.
content-hash: a from-scratch pure-Python BLAKE3 (checked against the BLAKE3 test values for ""
              and "abc"), over "nibble clip v1" || mime || 0x00 || data, plus the text rules.
pairing-uri:  a separate Python parser written from 02 §2.1 and the rule order documented in
              crates/nibble-crypto/src/uri.rs, compared on every vector (result or error kind).

Standard library only. Run from anywhere: python3 testvectors/tools/crosscheck_crypto.py
"""

import base64
import hashlib
import hmac
import ipaddress
import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
FAILURES = []


def load(area):
    data = json.loads((ROOT / "testvectors" / f"{area}.json").read_text())
    assert data["format"] == 1 and data["area"] == area
    return data["vectors"]


def check(area, name, got, want):
    if got != want:
        FAILURES.append(f"{area}/{name}: got {got!r}, want {want!r}")


# --- Ed25519 points (RFC 8032) ----------------------------------------------------------------

P = 2**255 - 19
D = (-121665 * pow(121666, P - 2, P)) % P
SQRT_M1 = pow(2, (P - 1) // 4, P)


def decode_point(b):
    """RFC 8032 §5.1.3. Returns (x, y) or None."""
    if len(b) != 32:
        return None
    n = int.from_bytes(b, "little")
    sign = n >> 255
    y = n & ((1 << 255) - 1)
    if y >= P:
        return None
    x2 = (y * y - 1) * pow(D * y * y + 1, P - 2, P) % P
    if x2 == 0:
        if sign:
            return None
        return (0, y)
    x = pow(x2, (P + 3) // 8, P)
    if (x * x - x2) % P != 0:
        x = x * SQRT_M1 % P
    if (x * x - x2) % P != 0:
        return None
    if x & 1 != sign:
        x = P - x
    return (x, y)


def add(p1, p2):
    (x1, y1), (x2, y2) = p1, p2
    t = D * x1 * x2 * y1 * y2 % P
    x3 = (x1 * y2 + x2 * y1) * pow(1 + t, P - 2, P) % P
    y3 = (y1 * y2 + x1 * x2) * pow(1 - t, P - 2, P) % P
    return (x3, y3)


def encode_point(pt):
    x, y = pt
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


def small_order(pt):
    q = pt
    for _ in range(3):
        q = add(q, q)
    return q == (0, 1)


def valid_key(b):
    """'ok', 'invalid_length' or 'invalid_key' (01 §1.2)."""
    if len(b) != 32:
        return "invalid_length"
    pt = decode_point(b)
    if pt is None or small_order(pt):
        return "invalid_key"
    return "ok"


def check_device_id():
    for v in load("device-id"):
        pk = bytes.fromhex(v["input"]["pk"])
        res = valid_key(pk)
        if "error" in v:
            check("device-id", v["name"], res, v["error"])
            continue
        check("device-id", v["name"], res, "ok")
        h = hashlib.sha256(pk).digest()
        b32 = base64.b32encode(h).decode()
        fp = "-".join(b32[i : i + 4] for i in range(0, 32, 4))
        want = v["output"]
        check("device-id", v["name"], h[:16].hex(), want["device_id"])
        check("device-id", v["name"], base64.b32encode(h[:16]).decode().rstrip("=").lower(), want["device_id_b32"])
        check("device-id", v["name"], fp, want["fingerprint_text"])


# --- disc-tag, pairing-mac ---------------------------------------------------------------------


def check_disc_tag():
    for v in load("disc-tag"):
        key = bytes.fromhex(v["input"]["disc_key"])
        epoch = int(v["input"]["epoch"])
        mac = hmac.new(key, b"nibble disc v1" + epoch.to_bytes(8, "big"), hashlib.sha256).digest()
        tag = base64.b32encode(mac[:10]).decode().lower()
        check("disc-tag", v["name"], tag, v["output"]["tag_text"])


def check_pairing_mac():
    for v in load("pairing-mac"):
        i = {k: bytes.fromhex(x) for k, x in v["input"].items()}
        body = i["exporter"] + i["pk_r"] + i["pk_i"]
        assert len(body) == 96
        mi = hmac.new(i["s"], b"I" + body, hashlib.sha256).hexdigest()
        mr = hmac.new(i["s"], b"R" + body, hashlib.sha256).hexdigest()
        check("pairing-mac", v["name"], (mi, mr), (v["output"]["mac_i"], v["output"]["mac_r"]))


# --- pairing-code: ristretto255 (RFC 9496) and CPace (draft-irtf-cfrg-cpace-21) ------------------

Q = 2**252 + 27742317777372353535851937790883648493  # the group order


def neg(x):
    return x % P & 1


def absolute(x):
    x %= P
    return P - x if x & 1 else x


def sqrt_ratio(u, v):
    """RFC 9496 §4.2: (u/v is a square, the root of u/v or of SQRT_M1*u/v)."""
    r = u * pow(v, 3, P) * pow(u * pow(v, 7, P), (P - 5) // 8, P) % P
    c = v * r * r % P
    ok, flipped, flipped_i = c == u % P, c == -u % P, c == -u * SQRT_M1 % P
    if flipped or flipped_i:
        r = r * SQRT_M1 % P
    return ok or flipped, absolute(r)


INVSQRT_A_MINUS_D = sqrt_ratio(1, -1 - D)[1]
SQRT_AD_MINUS_ONE = P - sqrt_ratio(-D - 1, 1)[1]  # RFC 9496 §4.1 takes the odd root here


def ristretto_map(b):
    """MAP of RFC 9496 §4.3.4, to affine Edwards coordinates."""
    t = int.from_bytes(b, "little") & ((1 << 255) - 1)
    r = SQRT_M1 * t * t % P
    u = (r + 1) * (1 - D * D) % P
    v = (-1 - r * D) * (r + D) % P
    ok, s = sqrt_ratio(u, v)
    c = -1
    if not ok:
        s = -absolute(s * t) % P
        c = r
    n = (c * (r - 1) * (D - 1) ** 2 - v) % P
    w0, w1, w2, w3 = 2 * s * v, n * SQRT_AD_MINUS_ONE, 1 - s * s, 1 + s * s
    return (w0 * pow(w1, P - 2, P) % P, w2 * pow(w3, P - 2, P) % P)


def ristretto_encode(pt):
    """RFC 9496 §4.3.2 with Z = 1."""
    x, y = pt
    t = x * y % P
    u1, u2 = (1 + y) * (1 - y) % P, t
    _, inv = sqrt_ratio(1, u1 * u2 * u2)
    den1, den2 = inv * u1 % P, inv * u2 % P
    z_inv = den1 * den2 * t % P
    if neg(t * z_inv):
        x, y, den = y * SQRT_M1 % P, x * SQRT_M1 % P, den1 * INVSQRT_A_MINUS_D % P
    else:
        den = den2
    if neg(x * z_inv):
        y = -y
    return absolute(den * (1 - y)).to_bytes(32, "little")


def ristretto_decode(b):
    """RFC 9496 §4.3.1; None if invalid."""
    s = int.from_bytes(b, "little")
    if s >= P or s & 1:
        return None
    u1, u2 = (1 - s * s) % P, (1 + s * s) % P
    v = (-D * u1 * u1 - u2 * u2) % P
    ok, inv = sqrt_ratio(1, v * u2 * u2)
    den_x = inv * u2 % P
    x = absolute(2 * s * den_x)
    y = u1 * inv * den_x * v % P
    if not ok or neg(x * y) or y == 0:
        return None
    return (x, y)


def mul(k, pt):
    out = (0, 1)
    while k:
        if k & 1:
            out = add(out, pt)
        pt = add(pt, pt)
        k >>= 1
    return out


def lv(*parts):
    assert all(len(p) < 128 for p in parts)  # longer ones need more length bytes
    return b"".join(bytes([len(p)]) + p for p in parts)


def check_pairing_code():
    # RFC 9496 Appendix A.1: the generator is the Ed25519 base point.
    base = decode_point(bytes.fromhex("5866666666666666666666666666666666666666666666666666666666666666"))
    gen = bytes.fromhex("e2f2ae0a6abc4e71a884a961c500515f58e30b6aa582dd8db6a65945e08d2d76")
    assert ristretto_encode(base) == gen and ristretto_encode(ristretto_decode(gen)) == gen
    for v in load("pairing-code"):
        i = {k: bytes.fromhex(x) for k, x in v["input"].items() if k != "code_text"}
        if "share_i" in i:
            pt = ristretto_decode(i["share_i"])
            good = pt is not None and ristretto_encode(pt) != bytes(32)
            check("pairing-code", v["name"], "ok" if good else "invalid_share", v["error"])
            continue
        prs, sid, dsi = v["input"]["code_text"].encode(), i["exporter"], b"CPaceRistretto255"
        ci = lv(b"nibble-pair v2", i["pk_i"], i["pk_r"])
        pad = bytes(128 - 1 - len(lv(prs)) - len(lv(dsi)))
        h = hashlib.sha512(lv(dsi, prs, pad, ci, sid)).digest()
        g_pt = add(ristretto_map(h[:32]), ristretto_map(h[32:]))
        a, b = (int.from_bytes(i[k], "little") for k in ("scalar_i", "scalar_r"))
        assert 0 < a < Q and 0 < b < Q
        ya, yb = ristretto_encode(mul(a, g_pt)), ristretto_encode(mul(b, g_pt))
        k = ristretto_encode(mul(a, ristretto_decode(yb)))
        assert k == ristretto_encode(mul(b, ristretto_decode(ya))) and k != bytes(32)
        isk = hashlib.sha512(lv(dsi + b"_ISK", sid, k) + lv(ya, b"I", yb, b"R")).digest()
        body = sid + i["pk_r"] + i["pk_i"] + ya + yb
        macs = [hmac.new(isk, b"nibble-pair v2 confirm " + r + body, hashlib.sha256) for r in (b"I", b"R")]
        got = {"share_i": ya, "share_r": yb, "isk": isk, "mac_i": macs[0].digest(), "mac_r": macs[1].digest()}
        check("pairing-code", v["name"], {k: x.hex() for k, x in got.items()}, v["output"])


# --- BLAKE3 (pure Python, from the BLAKE3 specification) ---------------------------------------

IV = [0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19]
PERM = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8]
CHUNK_START, CHUNK_END, PARENT, ROOT_FLAG = 1, 2, 4, 8
M32 = 0xFFFFFFFF


def rotr(x, n):
    return ((x >> n) | (x << (32 - n))) & M32


def g(s, a, b, c, d, mx, my):
    s[a] = (s[a] + s[b] + mx) & M32
    s[d] = rotr(s[d] ^ s[a], 16)
    s[c] = (s[c] + s[d]) & M32
    s[b] = rotr(s[b] ^ s[c], 12)
    s[a] = (s[a] + s[b] + my) & M32
    s[d] = rotr(s[d] ^ s[a], 8)
    s[c] = (s[c] + s[d]) & M32
    s[b] = rotr(s[b] ^ s[c], 7)


def compress(cv, block, counter, block_len, flags):
    m = [int.from_bytes(block[4 * i : 4 * i + 4], "little") for i in range(16)]
    s = cv[:] + IV[:4] + [counter & M32, (counter >> 32) & M32, block_len, flags]
    for r in range(7):
        g(s, 0, 4, 8, 12, m[0], m[1])
        g(s, 1, 5, 9, 13, m[2], m[3])
        g(s, 2, 6, 10, 14, m[4], m[5])
        g(s, 3, 7, 11, 15, m[6], m[7])
        g(s, 0, 5, 10, 15, m[8], m[9])
        g(s, 1, 6, 11, 12, m[10], m[11])
        g(s, 2, 7, 8, 13, m[12], m[13])
        g(s, 3, 4, 9, 14, m[14], m[15])
        if r < 6:
            m = [m[PERM[i]] for i in range(16)]
    for i in range(8):
        s[i] ^= s[i + 8]
        s[i + 8] ^= cv[i]
    return s


def chunk_output(chunk, counter):
    """The final compression inputs of one chunk (≤ 1024 bytes): (cv, block, counter, len, flags)."""
    blocks = [chunk[i : i + 64] for i in range(0, len(chunk), 64)] or [b""]
    cv = IV[:]
    for n, blk in enumerate(blocks):
        flags = (CHUNK_START if n == 0 else 0) | (CHUNK_END if n == len(blocks) - 1 else 0)
        if n == len(blocks) - 1:
            return (cv, blk.ljust(64, b"\0"), counter, len(blk), flags)
        cv = compress(cv, blk, counter, 64, flags)[:8]


def cv_of(out):
    cv, blk, ctr, ln, fl = out
    return compress(cv, blk, ctr, ln, fl)[:8]


def tree(chunks, counter):
    if len(chunks) == 1:
        return chunk_output(chunks[0], counter)
    left = 1
    while left * 2 < len(chunks):
        left *= 2
    lcv = cv_of(tree(chunks[:left], counter))
    rcv = cv_of(tree(chunks[left:], counter + left))
    block = b"".join(w.to_bytes(4, "little") for w in lcv + rcv)
    return (IV[:], block, 0, 64, PARENT)


def blake3(data):
    chunks = [data[i : i + 1024] for i in range(0, len(data), 1024)] or [b""]
    cv, blk, ctr, ln, fl = tree(chunks, 0)
    words = compress(cv, blk, ctr, ln, fl | ROOT_FLAG)[:8]
    return b"".join(w.to_bytes(4, "little") for w in words)


def check_content_hash():
    assert blake3(b"").hex() == "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
    assert blake3(b"abc").hex() == "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
    for v in load("content-hash"):
        mime = v["input"]["mime_text"]
        data = bytes.fromhex(v["input"]["data"])
        got = None
        if mime == "text/plain;charset=utf-8":
            if not data:
                got = "empty"
            else:
                try:
                    data.decode("utf-8", errors="strict")
                except UnicodeDecodeError:
                    got = "invalid_utf8"
        if got is None:
            got = blake3(b"nibble clip v1" + mime.encode() + b"\0" + data).hex()
            check("content-hash", v["name"], got, v.get("output", {}).get("hash", v.get("error")))
        else:
            check("content-hash", v["name"], got, v.get("error"))


# --- pairing-uri ---------------------------------------------------------------------------------

UNRESERVED = set(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~")
QUERY_RAW = UNRESERVED | set(b"!$&'()*+,;=:@/?")
HEX = set(b"0123456789abcdefABCDEF")


class UriErr(Exception):
    pass


def pct_decode(raw):
    out, i = bytearray(), 0
    while i < len(raw):
        if raw[i] == ord("%"):
            h = raw[i + 1 : i + 3]
            if len(h) != 2 or not all(c in HEX for c in h):
                raise UriErr("bad_escape")
            out.append(int(h, 16))
            i += 3
        else:
            out.append(raw[i])
            i += 1
    return bytes(out)


def b64url(text, n):
    if len(text) != (n * 4 + 2) // 3 or not all(c in UNRESERVED - set(b".~") for c in text.encode()):
        return None
    try:
        raw = base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))
    except Exception:
        return None
    if len(raw) != n or base64.urlsafe_b64encode(raw).decode().rstrip("=") != text:
        return None  # wrong length or non-canonical trailing bits
    return raw


def parse_port(s):
    if not s or len(s) > 5 or s[0] == "0" or not s.isdigit() or not s.isascii():
        return None
    p = int(s)
    return p if 1 <= p <= 65535 else None


def bad_ip(ip):
    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped:
        ip = ip.ipv4_mapped
    if ip.is_unspecified or ip.is_multicast:
        return True
    return isinstance(ip, ipaddress.IPv4Address) and ip == ipaddress.IPv4Address("255.255.255.255")


def parse_addr(s):
    try:
        if s.startswith("["):
            inner, sep, port = s[1:].partition("]:")
            if not sep or "%" in inner:
                return None
            ip = ipaddress.IPv6Address(inner)
        else:
            host, sep, port = s.rpartition(":")
            if not sep:
                return None
            ip = ipaddress.IPv4Address(host)  # rejects leading zeros
    except ValueError:
        return None
    p = parse_port(port)
    if p is None or bad_ip(ip):
        return None
    if ip.version == 4:
        return f"{ip}:{p}"
    if ip.ipv4_mapped:  # RFC 5952 §5 mixed notation, as Rust prints it
        return f"[::ffff:{ip.ipv4_mapped}]:{p}"
    return f"[{ip.compressed}]:{p}"


def py_parse(uri):
    raw = uri.encode()
    if len(raw) > 512:
        raise UriErr("too_long")
    scheme, sep, rest = uri.partition(":")
    if not sep or scheme.lower() != "nibble" or not rest.startswith("//"):
        raise UriErr("bad_scheme")
    rest = rest[2:]
    if "#" in rest:
        raise UriErr("bad_scheme")
    before, has_q, query = rest.partition("?")
    host, slash, path = before.partition("/")
    if host.lower() != "pair" or (slash and path != ""):
        raise UriErr("bad_scheme")
    params = {}
    for seg in query.split("&") if has_q else []:
        if not seg:
            continue
        if not all(c in QUERY_RAW or c == ord("%") for c in seg.encode()):
            raise UriErr("bad_escape")
        name, _, value = seg.partition("=")
        value = pct_decode(value.encode())
        if name in ("v", "pk", "s", "a", "n"):
            if name in params:
                raise UriErr("duplicate_param")
            params[name] = value
    if any(k not in params for k in ("v", "pk", "s", "a")):
        raise UriErr("missing_param")
    if params["v"] != b"1":
        raise UriErr("unsupported_version")
    try:
        pk = b64url(params["pk"].decode("ascii"), 32)
    except UnicodeDecodeError:
        pk = None
    if pk is None or valid_key(pk) != "ok":
        raise UriErr("bad_key")
    try:
        s = b64url(params["s"].decode("ascii"), 16)
    except UnicodeDecodeError:
        s = None
    if s is None:
        raise UriErr("bad_secret")
    try:
        entries = params["a"].decode("utf-8").split(",")
    except UnicodeDecodeError:
        raise UriErr("bad_address")
    if len(entries) > 8:
        raise UriErr("bad_address")
    addrs = [parse_addr(e) for e in entries]
    if None in addrs:
        raise UriErr("bad_address")
    name = None
    if "n" in params:
        if len(params["n"]) > 64:
            raise UriErr("bad_name")
        try:
            name = params["n"].decode("utf-8")
        except UnicodeDecodeError:
            raise UriErr("bad_name")
        name = name or None
    out = {"v": 1, "pk": pk.hex(), "s": s.hex(), "addrs": addrs}
    if name is not None:
        out["name_text"] = name
    return out


def py_encode(out):
    def enc(b):
        return "".join(chr(c) if c in UNRESERVED or c in b":," else f"%{c:02X}" for c in b)

    pk = base64.urlsafe_b64encode(bytes.fromhex(out["pk"])).decode().rstrip("=")
    s = base64.urlsafe_b64encode(bytes.fromhex(out["s"])).decode().rstrip("=")
    uri = f"nibble://pair?v=1&pk={pk}&s={s}&a={enc(','.join(out['addrs']).encode())}"
    if "name_text" in out:
        uri += "&n=" + enc(out["name_text"].encode())
    return uri


def check_pairing_uri():
    for v in load("pairing-uri"):
        uri = v["input"]["uri_text"]
        try:
            got = py_parse(uri)
            got["canonical"] = py_encode(got) == uri
        except UriErr as e:
            got = str(e)
        check("pairing-uri", v["name"], got, v.get("output", v.get("error")))


def main():
    check_device_id()
    check_disc_tag()
    check_pairing_code()
    check_pairing_mac()
    check_content_hash()
    check_pairing_uri()
    if FAILURES:
        print("\n".join(FAILURES))
        sys.exit(1)
    print("crosscheck_crypto: device-id, disc-tag, pairing-code, pairing-mac, content-hash, pairing-uri OK")


if __name__ == "__main__":
    main()
