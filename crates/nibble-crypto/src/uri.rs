// SPDX-License-Identifier: GPL-3.0-or-later
//! The pairing URI codec (docs/protocol/02 §2.1).
//!
//! ```text
//! nibble://pair?v=1&pk=<b64url pk_R>&s=<b64url s>&a=<addr>,<addr>,...&n=<name>
//! ```
//!
//! The parser is network-facing in effect (a QR code is attacker-controllable) and strict. The
//! choices this implementation makes inside the spec's wording:
//! - Checks run in this order, and the first failure is the result: length (`too_long`);
//!   structure: scheme, `//`, host, no userinfo, port or fragment, path empty or `/`
//!   (`bad_scheme`); the query, segment by segment in order: raw characters and escapes
//!   (`bad_escape`), duplicated known parameter (`duplicate_param`); then missing `v`, `pk`,
//!   `s`, `a` (`missing_param`); then `v`, `pk`, `s`, `a`, `n` in that order.
//! - Raw characters allowed in the query are RFC 3986 `query` characters (unreserved,
//!   sub-delims, `:`, `@`, `/`, `?`) and `%XX` escapes; anything else (space, `[`, `]`,
//!   non-ASCII, controls, ...) is `bad_escape`.
//! - Parameter names are matched exactly (case-sensitive, not percent-decoded). Empty segments
//!   (`&&`) are skipped; a segment without `=` has an empty value.
//! - An empty `n` is treated as absent.
//!
//! The URI is a secret until used or expired: nothing here logs it, and `Debug` redacts `s`.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use zeroize::{Zeroize, Zeroizing};

use crate::identity::PublicKey;
use crate::pairing::PairingSecret;

/// Maximum length of a pairing URI in bytes.
pub const PAIRING_URI_MAX_LEN: usize = 512;
/// Maximum number of addresses in `a`.
pub const PAIRING_URI_MAX_ADDRS: usize = 8;
/// Maximum length of `n` in bytes after percent-decoding.
pub const PAIRING_URI_MAX_NAME: usize = nibble_proto::limits::MAX_NAME_BYTES;
/// The pairing URI version this implementation reads and writes.
pub const PAIRING_URI_VERSION: u32 = 1;
/// The URI prefix of every generated link (`nibble://pair?`).
pub const PAIRING_URI_PREFIX: &str = "nibble://pair?";

/// Why a pairing URI was refused. Kinds match the `pairing-uri` vectors (10 §10.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UriError {
    /// Not `nibble://pair`, or a userinfo, port, path or fragment.
    #[error("not a pairing link")]
    BadScheme,
    /// Longer than 512 bytes.
    #[error("pairing link too long")]
    TooLong,
    /// A malformed `%XX` escape or a character that must be escaped.
    #[error("malformed escape in pairing link")]
    BadEscape,
    /// A known parameter appears twice.
    #[error("duplicated parameter in pairing link")]
    DuplicateParam,
    /// `v`, `pk`, `s` or `a` is missing.
    #[error("missing parameter in pairing link")]
    MissingParam,
    /// `v` is not `1`: the user needs a newer app.
    #[error("unsupported pairing link version")]
    UnsupportedVersion,
    /// `pk` is not a valid 32-byte key, or it is our own key.
    #[error("invalid key in pairing link")]
    BadKey,
    /// `s` is not 16 bytes.
    #[error("invalid secret in pairing link")]
    BadSecret,
    /// `a` is not 1–8 valid `ip:port` entries.
    #[error("invalid address in pairing link")]
    BadAddress,
    /// `n` is not UTF-8 of at most 64 bytes.
    #[error("invalid name in pairing link")]
    BadName,
}

impl UriError {
    /// The vector error kind (10 §10.3 `pairing-uri`).
    pub fn kind(&self) -> &'static str {
        match self {
            UriError::BadScheme => "bad_scheme",
            UriError::TooLong => "too_long",
            UriError::BadEscape => "bad_escape",
            UriError::DuplicateParam => "duplicate_param",
            UriError::MissingParam => "missing_param",
            UriError::UnsupportedVersion => "unsupported_version",
            UriError::BadKey => "bad_key",
            UriError::BadSecret => "bad_secret",
            UriError::BadAddress => "bad_address",
            UriError::BadName => "bad_name",
        }
    }
}

/// Generating a pairing URI failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GenerateError {
    /// No usable address (after dropping IPv6 link-local ones).
    #[error("no address to put in the pairing link")]
    NoAddress,
    /// An address the parser would refuse (unspecified, multicast, broadcast, port 0).
    #[error("address not valid in a pairing link")]
    BadAddress,
}

/// A parsed or generated pairing URI (version 1).
#[derive(Clone, PartialEq, Eq)]
pub struct PairingUri {
    /// The responder's key `pk_R` (validated).
    pub pk: PublicKey,
    /// The pairing secret `s`.
    pub secret: PairingSecret,
    /// 1–8 responder addresses, most likely first.
    pub addrs: Vec<SocketAddr>,
    /// The responder's display name hint (untrusted; `PairAccept.name` replaces it).
    pub name: Option<String>,
}

impl fmt::Debug for PairingUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingUri")
            .field("pk", &self.pk)
            .field("secret", &self.secret)
            .field("addrs", &self.addrs)
            .field("name", &self.name)
            .finish()
    }
}

/// Is this address refused in a pairing URI (`bad_address`)?
fn forbidden_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_unspecified() || a.is_multicast() || a.is_broadcast(),
        IpAddr::V6(a) => a.is_unspecified() || a.is_multicast(),
    }
}

/// RFC 3986 unreserved, plus `:` and `,`: written raw by the generator.
fn is_raw_on_encode(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':' | b',')
}

/// RFC 3986 `query` characters other than `%`: accepted raw by the parser.
fn is_raw_on_decode(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'/'
                | b'?'
        )
}

fn encode_value(out: &mut String, value: &[u8]) {
    for &b in value {
        if is_raw_on_encode(b) {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(b"0123456789ABCDEF"[usize::from(b >> 4)]));
            out.push(char::from(b"0123456789ABCDEF"[usize::from(b & 0xf)]));
        }
    }
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a raw value (escapes in either case; `+` is literal).
fn decode_value(raw: &str) -> Result<Zeroizing<Vec<u8>>, UriError> {
    let bytes = raw.as_bytes();
    let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let hi = bytes.get(i + 1).copied().and_then(hex_digit);
            let lo = bytes.get(i + 2).copied().and_then(hex_digit);
            match (hi, lo) {
                (Some(h), Some(l)) => out.push(h << 4 | l),
                _ => return Err(UriError::BadEscape),
            }
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    Ok(out)
}

/// Port: 1–5 digits, no leading zero, 1..=65535.
fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || s.len() > 5 || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u16>().ok().filter(|p| *p != 0)
}

/// One `a` entry: `1.2.3.4:port` or `[v6]:port`, a literal address (no host names, no zone).
fn parse_addr(s: &str) -> Option<SocketAddr> {
    let (ip, port) = if let Some(rest) = s.strip_prefix('[') {
        let (inner, port) = rest.split_once("]:")?;
        (IpAddr::V6(inner.parse::<Ipv6Addr>().ok()?), port)
    } else {
        let (host, port) = s.rsplit_once(':')?;
        (IpAddr::V4(host.parse::<Ipv4Addr>().ok()?), port)
    };
    let port = parse_port(port)?;
    if forbidden_ip(ip) {
        return None;
    }
    Some(SocketAddr::new(ip, port))
}

/// Scheme, host, path; returns the query (without `?`), or `None` if there is no query.
fn split_structure(s: &str) -> Result<Option<&str>, UriError> {
    let (scheme, rest) = s.split_once(':').ok_or(UriError::BadScheme)?;
    if !scheme.eq_ignore_ascii_case("nibble") {
        return Err(UriError::BadScheme);
    }
    let rest = rest.strip_prefix("//").ok_or(UriError::BadScheme)?;
    if rest.contains('#') {
        return Err(UriError::BadScheme);
    }
    let (before_query, query) = match rest.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (rest, None),
    };
    let (host, path) = match before_query.find('/') {
        Some(i) => before_query.split_at(i),
        None => (before_query, ""),
    };
    if !host.eq_ignore_ascii_case("pair") || !(path.is_empty() || path == "/") {
        return Err(UriError::BadScheme);
    }
    Ok(query)
}

#[derive(Default)]
struct Params {
    v: Option<Zeroizing<Vec<u8>>>,
    pk: Option<Zeroizing<Vec<u8>>>,
    s: Option<Zeroizing<Vec<u8>>>,
    a: Option<Zeroizing<Vec<u8>>>,
    n: Option<Zeroizing<Vec<u8>>>,
}

fn split_params(query: &str) -> Result<Params, UriError> {
    let mut p = Params::default();
    for seg in query.split('&') {
        if seg.is_empty() {
            continue;
        }
        if !seg.bytes().all(|b| b == b'%' || is_raw_on_decode(b)) {
            return Err(UriError::BadEscape);
        }
        let (name, raw) = seg.split_once('=').unwrap_or((seg, ""));
        let value = decode_value(raw)?;
        let slot = match name {
            "v" => &mut p.v,
            "pk" => &mut p.pk,
            "s" => &mut p.s,
            "a" => &mut p.a,
            "n" => &mut p.n,
            _ => continue,
        };
        if slot.is_some() {
            return Err(UriError::DuplicateParam);
        }
        *slot = Some(value);
    }
    Ok(p)
}

impl PairingUri {
    /// Parse a pairing URI with every rule of 02 §2.1 except "differs from our own key"; use
    /// [`PairingUri::parse_for`] in the app.
    pub fn parse(s: &str) -> Result<Self, UriError> {
        if s.len() > PAIRING_URI_MAX_LEN {
            return Err(UriError::TooLong);
        }
        let query = split_structure(s)?.unwrap_or("");
        let p = split_params(query)?;
        let (Some(v), Some(pk), Some(sec), Some(a)) = (&p.v, &p.pk, &p.s, &p.a) else {
            return Err(UriError::MissingParam);
        };
        if v.as_slice() != b"1" {
            return Err(UriError::UnsupportedVersion);
        }
        let pk = std::str::from_utf8(pk)
            .ok()
            .and_then(|t| PublicKey::from_b64url(t).ok())
            .ok_or(UriError::BadKey)?;
        let secret = std::str::from_utf8(sec)
            .ok()
            .and_then(PairingSecret::from_b64url)
            .ok_or(UriError::BadSecret)?;
        let a = std::str::from_utf8(a).map_err(|_| UriError::BadAddress)?;
        let entries: Vec<&str> = a.split(',').collect();
        if entries.len() > PAIRING_URI_MAX_ADDRS {
            return Err(UriError::BadAddress);
        }
        let addrs = entries
            .into_iter()
            .map(parse_addr)
            .collect::<Option<Vec<_>>>()
            .ok_or(UriError::BadAddress)?;
        let name = match &p.n {
            None => None,
            Some(n) => {
                if n.len() > PAIRING_URI_MAX_NAME {
                    return Err(UriError::BadName);
                }
                let n = std::str::from_utf8(n).map_err(|_| UriError::BadName)?;
                (!n.is_empty()).then(|| n.to_owned())
            }
        };
        Ok(Self {
            pk,
            secret,
            addrs,
            name,
        })
    }

    /// [`PairingUri::parse`], and `pk` must differ from `own` (`bad_key`).
    pub fn parse_for(s: &str, own: &PublicKey) -> Result<Self, UriError> {
        let uri = Self::parse(s)?;
        if uri.pk == *own {
            return Err(UriError::BadKey);
        }
        Ok(uri)
    }

    /// The canonical encoding of these fields (parameters in spec order, the generator's
    /// escaping). Does not shorten: use [`PairingUri::generate`] to stay within 512 bytes.
    pub fn to_uri(&self) -> Zeroizing<String> {
        let mut out = Zeroizing::new(String::with_capacity(PAIRING_URI_MAX_LEN));
        out.push_str(PAIRING_URI_PREFIX);
        out.push_str("v=1&pk=");
        out.push_str(&self.pk.to_b64url());
        out.push_str("&s=");
        let mut s = self.secret.to_b64url();
        out.push_str(&s);
        s.zeroize();
        out.push_str("&a=");
        let addrs: Vec<String> = self
            .addrs
            .iter()
            .map(|a| SocketAddr::new(a.ip(), a.port()).to_string())
            .collect();
        encode_value(&mut out, addrs.join(",").as_bytes());
        if let Some(n) = self.name.as_deref().filter(|n| !n.is_empty()) {
            out.push_str("&n=");
            encode_value(&mut out, n.as_bytes());
        }
        out
    }

    /// Build the URI fields for a pairing window (02 §2.1, generator rules): drops IPv6
    /// link-local addresses, keeps at most 8 addresses in the given order, truncates the name to
    /// 64 bytes, then, while the URI exceeds 512 bytes, drops addresses from the end (keeping
    /// one) and then shortens the name at a character boundary or omits it.
    pub fn generate(
        pk: PublicKey,
        secret: PairingSecret,
        addrs: &[SocketAddr],
        name: Option<&str>,
    ) -> Result<Self, GenerateError> {
        let mut kept = Vec::new();
        for a in addrs {
            if forbidden_ip(a.ip()) || a.port() == 0 {
                return Err(GenerateError::BadAddress);
            }
            if let IpAddr::V6(v6) = a.ip()
                && v6.is_unicast_link_local()
            {
                continue;
            }
            // Strip any zone ID / flow info: only ip and port are ever written.
            kept.push(SocketAddr::new(a.ip(), a.port()));
        }
        kept.truncate(PAIRING_URI_MAX_ADDRS);
        if kept.is_empty() {
            return Err(GenerateError::NoAddress);
        }
        let name = name.filter(|n| !n.is_empty()).map(|n| {
            let mut end = n.len().min(PAIRING_URI_MAX_NAME);
            while !n.is_char_boundary(end) {
                end -= 1;
            }
            n[..end].to_owned()
        });
        let mut uri = Self {
            pk,
            secret,
            addrs: kept,
            name,
        };
        while uri.to_uri().len() > PAIRING_URI_MAX_LEN {
            if uri.addrs.len() > 1 {
                uri.addrs.pop();
            } else if let Some(n) = uri.name.as_mut() {
                n.pop();
                if n.is_empty() {
                    uri.name = None;
                }
            } else {
                unreachable!("one address and no name always fit in 512 bytes");
            }
        }
        Ok(uri)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    fn key() -> PublicKey {
        Identity::generate().public_key()
    }

    fn sock(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn round_trip() {
        let uri = PairingUri::generate(
            key(),
            PairingSecret::generate(),
            &[sock("192.168.1.2:50000"), sock("[fd00::1]:50000")],
            Some("Lap top ü"),
        )
        .unwrap();
        let text = uri.to_uri();
        assert!(text.contains("&a=192.168.1.2:50000,%5Bfd00::1%5D:50000&n=Lap%20top%20%C3%BC"));
        assert_eq!(PairingUri::parse(&text).unwrap(), uri);
        let own = uri.pk;
        assert_eq!(PairingUri::parse_for(&text, &own), Err(UriError::BadKey));
        assert!(PairingUri::parse_for(&text, &key()).is_ok());
        assert!(!format!("{uri:?}").contains(&uri.secret.to_b64url()));
    }

    #[test]
    fn generator_shortens() {
        let v6: Vec<SocketAddr> = (0..10)
            .map(|i| sock(&format!("[2001:db8:1234:5678:9abc:def0:1234:{i:x}]:65535")))
            .collect();
        let long_name = "ü".repeat(40); // 80 bytes, truncated to 64 = 32 chars
        let uri =
            PairingUri::generate(key(), PairingSecret::generate(), &v6, Some(&long_name)).unwrap();
        let text = uri.to_uri();
        assert!(text.len() <= PAIRING_URI_MAX_LEN, "{}", text.len());
        assert!(uri.addrs.len() < 8 && !uri.addrs.is_empty());
        assert_eq!(PairingUri::parse(&text).unwrap(), uri);
        // Link-local only: nothing left.
        assert_eq!(
            PairingUri::generate(
                key(),
                PairingSecret::generate(),
                &[sock("[fe80::1]:5000")],
                None
            ),
            Err(GenerateError::NoAddress)
        );
        assert_eq!(
            PairingUri::generate(
                key(),
                PairingSecret::generate(),
                &[sock("0.0.0.0:5000")],
                None
            ),
            Err(GenerateError::BadAddress)
        );
    }

    #[test]
    fn addresses() {
        for ok in [
            "1.2.3.4:1",
            "10.0.0.1:65535",
            "[2001:db8::1]:443",
            "[::ffff:10.0.0.1]:9",
        ] {
            assert!(parse_addr(ok).is_some(), "{ok}");
        }
        for bad in [
            "1.2.3.4:0",
            "1.2.3.4:65536",
            "1.2.3.4:080",
            "1.2.3.4",
            "01.2.3.4:5",
            "host:5",
            "[fe80::1%eth0]:5",
            "2001:db8::1:5",
            "[2001:db8::1]5",
            "0.0.0.0:5",
            "[::]:5",
            "224.0.0.1:5",
            "[ff02::1]:5",
            "255.255.255.255:5",
            "[::ffff:255.255.255.255]:5",
            "1.2.3.4:+5",
            "",
        ] {
            assert!(parse_addr(bad).is_none(), "{bad}");
        }
    }
}
