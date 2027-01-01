// SPDX-License-Identifier: GPL-3.0-or-later
//! `_nibble-pair._udp` (docs/protocol/06 §6.7): a device that shows an 8-digit code announces
//! itself with its name, only while it does, so that the other one can offer it in a list.
//!
//! What is found here is untrusted: anyone on the network can announce anything. It is only a
//! place to dial; the code decides who is there (02 §2.7).

use std::net::SocketAddr;

use nibble_crypto::DiscTag;

/// The DNS-SD service type.
pub const PAIRING_SERVICE_TYPE: &str = "_nibble-pair._udp.local.";
/// TXT `v`: the pairing version of codes (`PairRequest.v`, 02 §2.7).
const TXT_VERSION: &str = "2";
/// Longest name taken from an announcement, in bytes (04 §4.3).
const MAX_NAME: usize = 64;
const MAX_KIND: usize = 16;

/// What to announce while a window with a code is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingAdvertisement {
    /// The instance name: random and new for every window ([`DiscTag::random`]), so it says
    /// nothing and is not the rotating tag of `_nibble._udp`.
    pub instance: DiscTag,
    /// The display name. Visible to everyone on the network.
    pub name: String,
    /// The device kind as a word (`phone`, `laptop`, …).
    pub kind: String,
    /// The endpoint's port.
    pub port: u16,
}

impl PairingAdvertisement {
    /// The TXT strings.
    #[cfg_attr(not(any(feature = "mdns", feature = "avahi")), allow(dead_code))]
    pub(crate) fn txt(&self) -> [(&'static str, String); 3] {
        [
            ("v", TXT_VERSION.to_owned()),
            ("n", clean_name(&self.name)),
            ("k", self.kind.clone()),
        ]
    }
}

/// A device that shows a code. **Untrusted.**
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingDevice {
    /// Identifies the entry while it is shown.
    pub instance: DiscTag,
    /// Its name, cut to 64 bytes, without control, bidi or invisible characters. May be empty.
    pub name: String,
    /// Its kind: at most 16 lower-case letters, or empty.
    pub kind: String,
    /// Where to dial: local scope only, at most [`crate::MAX_ANNOUNCED_ADDRS`].
    pub addrs: Vec<SocketAddr>,
}

impl PairingDevice {
    /// From an announcement; `txt` looks up a TXT key. `None` if it is not one of ours, or for a
    /// version we do not speak. The addresses are not filtered yet.
    pub fn parse<'a>(
        instance: &str,
        txt: impl Fn(&str) -> Option<&'a [u8]>,
        addrs: Vec<SocketAddr>,
    ) -> Option<Self> {
        let instance = DiscTag::from_instance_name(instance)?;
        if txt("v")? != TXT_VERSION.as_bytes() {
            return None;
        }
        let text = |k| String::from_utf8_lossy(txt(k).unwrap_or_default()).into_owned();
        let kind = text("k");
        let kind_ok = kind.len() <= MAX_KIND && kind.bytes().all(|b| b.is_ascii_lowercase());
        Some(Self {
            instance,
            name: clean_name(&text("n")),
            kind: if kind_ok { kind } else { String::new() },
            addrs,
        })
    }
}

/// A name safe to show: no control, bidi or invisible characters, trimmed, at most 64 bytes.
fn clean_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let hidden = c.is_control()
            || matches!(c, '\u{AD}' | '\u{61C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
                | '\u{E0000}'..='\u{E007F}');
        if hidden || (out.is_empty() && c.is_whitespace()) {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LABEL: &str = "abcdefghijklmnop";

    fn parse(instance: &str, v: Option<&str>, n: &[u8], k: &str) -> Option<PairingDevice> {
        PairingDevice::parse(
            instance,
            |key| match key {
                "v" => v.map(str::as_bytes),
                "n" => Some(n),
                "k" => Some(k.as_bytes()),
                _ => None,
            },
            vec![],
        )
    }

    #[test]
    fn what_we_announce_parses() {
        let a = PairingAdvertisement {
            instance: DiscTag::random(),
            name: "Küche".into(),
            kind: "laptop".into(),
            port: 1,
        };
        let txt = a.txt();
        let get = |k: &str| txt.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_bytes());
        let d = PairingDevice::parse(a.instance.as_str(), get, vec![]).unwrap();
        assert_eq!((d.instance, d.name, d.kind), (a.instance, a.name, a.kind));
    }

    #[test]
    fn announcements_are_untrusted() {
        assert!(parse(LABEL, Some("2"), b"x", "phone").is_some());
        let renamed = parse(&format!("{LABEL} (2)"), Some("2"), b"x", "phone").unwrap();
        assert_eq!(renamed.instance.as_str(), LABEL);
        for (i, v) in [
            ("My PC", Some("2")),
            (LABEL, Some("3")),
            (LABEL, Some("")),
            (LABEL, None),
        ] {
            assert_eq!(parse(i, v, b"x", "phone"), None, "{i} {v:?}");
        }
        let name = |n: &[u8]| parse(LABEL, Some("2"), n, "").unwrap().name;
        assert_eq!(name(b" a\n\x1b[31mb\0 "), "a[31mb");
        assert_eq!(name("\u{202e}evil\u{2066}\u{200b}".as_bytes()), "evil");
        assert_eq!(name(&[0xff, b'x']), "\u{fffd}x");
        assert_eq!(name("ä".repeat(100).as_bytes()), "ä".repeat(32));
        assert_eq!(name(b"\n \t"), "");
        for k in ["Phone", "phone<b>", "abcdefghijklmnopq"] {
            assert_eq!(parse(LABEL, Some("2"), b"", k).unwrap().kind, "");
        }
    }
}
