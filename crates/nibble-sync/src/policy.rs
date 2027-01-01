// SPDX-License-Identifier: GPL-3.0-or-later
//! Sync policy: limits, `clip.text` capability parameters, sensitive-item rules and content
//! that is never synced (docs/protocol/05 §5.7–5.10, 08 §8.2–8.3, 07 §7.1).

use std::collections::BTreeMap;

use nibble_proto::v1::{Capability, Sensitivity};
use nibble_proto::validate;

use crate::image::MAX_IMAGE_BYTES_CEILING;

/// The text MIME type, in canonical form (05 §5.2).
pub const TEXT_MIME: &str = "text/plain;charset=utf-8";
/// Default local send limit: larger local copies are not offered (05 §5.7).
pub const DEFAULT_MAX_SEND_BYTES: u64 = 1 << 20;
/// Default TTL of a sensitive item, and the receiver's cap for it (05 §5.8).
pub const DEFAULT_SENSITIVE_TTL_SECONDS: u32 = 30;
/// The origin's latest own item is offered on (re)connect only while it is at most this old
/// (05 §5.7), and served for pulls only while it is at most this old (05 §5.6).
pub const LATEST_ITEM_MAX_AGE_MS: u64 = 10 * 60 * 1000;
/// Each `(id, mime)` is served at most this many times per session (04 §4.4).
pub const MAX_SERVES_PER_SESSION: u8 = 3;
/// Counter values are reserved (persisted) in blocks of this size (05 §5.1).
pub const COUNTER_RESERVE_BLOCK: u64 = 1000;

/// Capability names (08 §8.2).
pub const CAP_CLIP_TEXT: &str = "clip.text";
/// See [`CAP_CLIP_TEXT`].
pub const CAP_CLIP_PULL: &str = "clip.pull";
/// See [`CAP_CLIP_TEXT`].
pub const CAP_CLIP_IMAGE: &str = "clip.image";

/// The marker that must never be synced, matched ASCII case-insensitively (05 §5.7, 02 §2.1).
const PAIRING_MARKER: &[u8] = b"nibble://pair";

/// True if `data` contains `nibble://pair`, ASCII case-insensitive (05 §5.7).
pub fn contains_pairing_uri(data: &[u8]) -> bool {
    data.windows(PAIRING_MARKER.len())
        .any(|w| w.eq_ignore_ascii_case(PAIRING_MARKER))
}

/// True for `Sensitivity` values other than `NORMAL`, after mapping unknown values to
/// `SENSITIVE` (04 §4.1).
pub fn is_sensitive(wire_value: i32) -> bool {
    validate::sensitivity(wire_value) != Sensitivity::Normal
}

/// The TTL a receiver applies (05 §5.8, 04 §4.4): clamped to 86400 s; for a sensitive item,
/// 0 or a value above `own_sensitive_ttl` is replaced by `own_sensitive_ttl`. Non-sensitive
/// items keep their (clamped) value; 0 means no expiry.
pub fn effective_ttl(sensitive: bool, wire_ttl: u32, own_sensitive_ttl: u32) -> u32 {
    let ttl = validate::ttl_seconds(wire_ttl);
    if sensitive && (ttl == 0 || ttl > own_sensitive_ttl) {
        own_sensitive_ttl
    } else {
        ttl
    }
}

fn token_ok(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"!#$&-^_.+".contains(&b))
}

/// True if `mime` is in the canonical form of 05 §5.2: ASCII without whitespace, lowercase
/// `type/subtype` and parameter names, parameters joined with `;` as `name=value`, and the
/// value of `charset` lowercase. Values of other parameters may have any case.
pub fn is_canonical_mime(mime: &str) -> bool {
    if !mime.bytes().all(|b| b.is_ascii_graphic()) {
        return false;
    }
    let mut parts = mime.split(';');
    let essence = parts.next().unwrap_or_default();
    let Some((ty, sub)) = essence.split_once('/') else {
        return false;
    };
    if !token_ok(ty) || !token_ok(sub) {
        return false;
    }
    parts.all(|p| match p.split_once('=') {
        Some((name, value)) => {
            token_ok(name)
                && !value.is_empty()
                && (name != "charset" || !value.bytes().any(|b| b.is_ascii_uppercase()))
        }
        None => false,
    })
}

/// Which of our items a peer gets (05 §5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SendMode {
    /// Every item.
    #[default]
    Auto,
    /// Only items the user sent on purpose (`ClipSource::Manual`).
    Manual,
    /// None.
    Never,
}

impl SendMode {
    /// `auto`, `manual` or `never`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Never => "never",
        }
    }

    /// The reverse of [`SendMode::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Auto, Self::Manual, Self::Never]
            .into_iter()
            .find(|m| m.as_str() == s)
    }

    /// Anything can be sent at all.
    pub fn is_on(self) -> bool {
        self != Self::Never
    }
}

impl From<bool> for SendMode {
    /// A plain switch: on is [`SendMode::Auto`], off is [`SendMode::Never`].
    fn from(on: bool) -> Self {
        if on { Self::Auto } else { Self::Never }
    }
}

/// What happens with items of a peer (05 §5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecvMode {
    /// Written to the clipboard.
    #[default]
    Auto,
    /// Kept until the user takes or discards them.
    Ask,
    /// Not accepted.
    Never,
}

impl RecvMode {
    /// `auto`, `ask` or `never`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::Never => "never",
        }
    }

    /// The reverse of [`RecvMode::as_str`].
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Auto, Self::Ask, Self::Never]
            .into_iter()
            .find(|m| m.as_str() == s)
    }

    /// Anything is accepted at all.
    pub fn is_on(self) -> bool {
        self != Self::Never
    }
}

impl From<bool> for RecvMode {
    /// A plain switch: on is [`RecvMode::Auto`], off is [`RecvMode::Never`].
    fn from(on: bool) -> Self {
        if on { Self::Auto } else { Self::Never }
    }
}

/// Local grants for one peer (set by the user; 05 §5.5 checks 6–7, 05 §5.8, 08 §8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerPolicy {
    /// Which of our items we offer to this peer.
    pub send: SendMode,
    /// What happens with items from this peer.
    pub recv: RecvMode,
    /// Our user opted in to *sending* sensitive items to this peer.
    pub send_sensitive: bool,
    /// Our user opted in to *receiving* sensitive items from this peer (advertised as
    /// `sensitive=1`).
    pub recv_sensitive: bool,
}

impl Default for PeerPolicy {
    /// Both directions automatic, sensitive items off (05 §5.8: not synced by default).
    fn default() -> Self {
        Self {
            send: SendMode::Auto,
            recv: RecvMode::Auto,
            send_sensitive: false,
            recv_sensitive: false,
        }
    }
}

impl PeerPolicy {
    /// The `clip.text` parameters to advertise to this peer (grants applied before
    /// advertising, 08 §8.2; the peer is not told whether we send by hand or ask), or `None` if neither direction is granted.
    pub fn advertised(&self) -> Option<ClipTextParams> {
        let (send, recv) = (self.send.is_on(), self.recv.is_on());
        (send || recv).then_some(ClipTextParams {
            send,
            recv,
            sensitive: recv && self.recv_sensitive,
        })
    }
}

/// `clip.text` direction (08 §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// `dir=send`.
    Send,
    /// `dir=recv`.
    Recv,
    /// `dir=both` (the default).
    Both,
}

/// The parameters of one side's `clip.text` capability (08 §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipTextParams {
    /// The advertiser will offer items.
    pub send: bool,
    /// The advertiser accepts offers.
    pub recv: bool,
    /// `sensitive=1`: the advertiser accepts sensitive items from the other side.
    pub sensitive: bool,
}

impl ClipTextParams {
    /// Parse the params map. `dir` absent means `both`; an unknown `dir` value allows neither
    /// direction (conservative). `sensitive` is true only for `1`. Unknown params are ignored.
    pub fn from_params(params: &BTreeMap<String, String>) -> Self {
        let (send, recv) = match params.get("dir").map(String::as_str) {
            None | Some("both") => (true, true),
            Some("send") => (true, false),
            Some("recv") => (false, true),
            Some(_) => (false, false),
        };
        Self {
            send,
            recv,
            sensitive: params.get("sensitive").map(String::as_str) == Some("1"),
        }
    }

    /// The `dir` value, if any direction is allowed.
    pub fn direction(&self) -> Option<Direction> {
        match (self.send, self.recv) {
            (true, true) => Some(Direction::Both),
            (true, false) => Some(Direction::Send),
            (false, true) => Some(Direction::Recv),
            (false, false) => None,
        }
    }

    /// The capability to advertise (version 1). `None` if no direction is allowed.
    pub fn to_capability(&self) -> Option<Capability> {
        let dir = match self.direction()? {
            Direction::Both => "both",
            Direction::Send => "send",
            Direction::Recv => "recv",
        };
        let mut params = BTreeMap::new();
        params.insert("dir".to_owned(), dir.to_owned());
        params.insert(
            "sensitive".to_owned(),
            if self.sensitive { "1" } else { "0" }.to_owned(),
        );
        Some(Capability {
            name: CAP_CLIP_TEXT.to_owned(),
            version: 1,
            params,
        })
    }

    /// The first `clip.text` entry of an advertised capability list (duplicates: only the first
    /// counts, 04 §4.3).
    pub fn from_capabilities(caps: &[Capability]) -> Option<Self> {
        caps.iter()
            .find(|c| c.name == CAP_CLIP_TEXT)
            .map(|c| Self::from_params(&c.params))
    }
}

/// The parameters of one side's `clip.image` capability (08 §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipImageParams {
    /// `dir` and `sensitive`, as for `clip.text`.
    pub dir: ClipTextParams,
    /// The largest image in bytes the advertiser accepts.
    pub max: u64,
}

impl ClipImageParams {
    /// The first `clip.image` entry of an advertised list. `None` also if `max` is missing or
    /// not a decimal number above 0: the capability then counts as absent.
    pub fn from_capabilities(caps: &[Capability]) -> Option<Self> {
        let cap = caps.iter().find(|c| c.name == CAP_CLIP_IMAGE)?;
        let max = cap.params.get("max")?;
        if max.is_empty() || !max.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // A number too large for u64 is still a number: clamped like any large one.
        let max = max.parse().unwrap_or(u64::MAX);
        (max > 0).then(|| Self {
            dir: ClipTextParams::from_params(&cap.params),
            max: max.min(MAX_IMAGE_BYTES_CEILING),
        })
    }

    /// The capability to advertise (version 1). `None` if no direction is allowed.
    pub fn to_capability(&self) -> Option<Capability> {
        let mut cap = self.dir.to_capability()?;
        cap.name = CAP_CLIP_IMAGE.to_owned();
        cap.params.insert("max".to_owned(), self.max.to_string());
        Some(cap)
    }
}

/// The `clip.image` part of [`SessionCaps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImageCaps {
    /// We may offer images to the peer, up to this many bytes.
    pub send_max: Option<u64>,
    /// The peer may offer images to us.
    pub recv: bool,
    /// The peer advertised `sensitive=1` for images.
    pub peer_accepts_sensitive: bool,
}

/// What a session with one peer allows, from both sides' advertisements (08 §8.3). Computed by
/// the session layer and handed to the engine on connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionCaps {
    /// We may offer items to the peer.
    pub send: bool,
    /// The peer may offer items to us.
    pub recv: bool,
    /// The peer advertised `sensitive=1`.
    pub peer_accepts_sensitive: bool,
    /// `clip.pull` is effective (both advertised it).
    pub pull: bool,
    /// What `clip.image` allows.
    pub image: ImageCaps,
}

impl SessionCaps {
    /// Combine what we advertised with what the peer advertised (08 §8.3).
    pub fn negotiate(
        local: Option<&ClipTextParams>,
        remote: Option<&ClipTextParams>,
        local_pull: bool,
        remote_pull: bool,
    ) -> Self {
        match (local, remote) {
            (Some(l), Some(r)) => Self {
                send: l.send && r.recv,
                recv: r.send && l.recv,
                peer_accepts_sensitive: r.sensitive,
                pull: local_pull && remote_pull,
                image: ImageCaps::default(),
            },
            _ => Self {
                pull: local_pull && remote_pull,
                ..Self::default()
            },
        }
    }

    /// Add what both sides advertised as `clip.image`; it needs `clip.pull`.
    pub fn with_images(
        mut self,
        local: Option<&ClipImageParams>,
        remote: Option<&ClipImageParams>,
    ) -> Self {
        if let (true, Some(l), Some(r)) = (self.pull, local, remote) {
            self.image = ImageCaps {
                send_max: (l.dir.send && r.dir.recv).then_some(r.max),
                recv: r.dir.send && l.dir.recv,
                peer_accepts_sensitive: r.dir.sensitive,
            };
        }
        self
    }

    /// True if `clip.image` is effective (at least one direction).
    pub fn clip_image(&self) -> bool {
        self.image.send_max.is_some() || self.image.recv
    }

    /// True if `clip.text` is effective (at least one direction).
    pub fn clip_text(&self) -> bool {
        self.send || self.recv
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_uri_detection() {
        assert!(contains_pairing_uri(b"nibble://pair?v=1"));
        assert!(contains_pairing_uri(b"see NIBBLE://Pair?x"));
        assert!(contains_pairing_uri(b"x nibble://pairing"));
        assert!(!contains_pairing_uri(b"nibble:/pair"));
        assert!(!contains_pairing_uri(b"nibble://pai"));
        assert!(!contains_pairing_uri(b""));
        // non-ASCII case folding is not applied (ASCII only)
        assert!(!contains_pairing_uri("nıbble://pair".as_bytes()));
    }

    #[test]
    fn ttl_rules() {
        assert_eq!(effective_ttl(true, 0, 30), 30);
        assert_eq!(effective_ttl(true, 31, 30), 30);
        assert_eq!(effective_ttl(true, 10, 30), 10);
        assert_eq!(effective_ttl(false, 0, 30), 0);
        assert_eq!(effective_ttl(false, 100, 30), 100);
        assert_eq!(effective_ttl(false, 100_000, 30), 86_400);
        assert!(is_sensitive(1) && is_sensitive(2) && is_sensitive(99));
        assert!(!is_sensitive(0));
    }

    #[test]
    fn canonical_mime() {
        assert!(is_canonical_mime(TEXT_MIME));
        assert!(is_canonical_mime("image/png"));
        assert!(is_canonical_mime("multipart/mixed;boundary=AbC"));
        assert!(!is_canonical_mime("text/plain;charset=UTF-8"));
        assert!(!is_canonical_mime("Text/plain"));
        assert!(!is_canonical_mime("text/plain; charset=utf-8"));
        assert!(!is_canonical_mime("text/plain;charset"));
        assert!(!is_canonical_mime("text/plain;Charset=utf-8"));
        assert!(!is_canonical_mime("textplain"));
        assert!(!is_canonical_mime("text/"));
    }

    #[test]
    fn image_caps() {
        let both = ClipTextParams::from_params(&BTreeMap::new());
        let params = |max| ClipImageParams { dir: both, max };
        let cap = params(1000).to_capability().unwrap();
        assert_eq!(cap.name, CAP_CLIP_IMAGE);
        assert_eq!(cap.params.get("max").map(String::as_str), Some("1000"));
        let parsed = |max: Option<&str>| {
            let mut c = cap.clone();
            c.params.remove("max");
            if let Some(m) = max {
                c.params.insert("max".into(), m.into());
            }
            ClipImageParams::from_capabilities(&[c]).map(|p| p.max)
        };
        assert_eq!(parsed(Some("1000")), Some(1000));
        assert_eq!(parsed(None), None);
        for bad in ["", "0", "-1", "+5", "1e6", "20 MiB"] {
            assert_eq!(parsed(Some(bad)), None, "{bad}");
        }
        for big in ["67108865", "99999999999999999999999"] {
            assert_eq!(parsed(Some(big)), Some(MAX_IMAGE_BYTES_CEILING), "{big}");
        }

        let s = SessionCaps::negotiate(Some(&both), Some(&both), true, true);
        assert!(!s.clip_image());
        let s = s.with_images(Some(&params(10)), Some(&params(20)));
        assert_eq!(s.image.send_max, Some(20));
        assert!(s.image.recv);
        // It needs `clip.pull`, and both sides.
        let s = SessionCaps::negotiate(Some(&both), Some(&both), true, false)
            .with_images(Some(&params(10)), Some(&params(20)));
        assert!(!s.clip_image());
        let s = SessionCaps::negotiate(None, None, true, true).with_images(Some(&params(10)), None);
        assert!(!s.clip_image());
    }

    #[test]
    fn caps_negotiation() {
        let both = ClipTextParams::from_params(&BTreeMap::new());
        assert_eq!(
            both,
            ClipTextParams {
                send: true,
                recv: true,
                sensitive: false
            }
        );
        let mut p = BTreeMap::new();
        p.insert("dir".into(), "recv".into());
        p.insert("sensitive".into(), "1".into());
        p.insert("future".into(), "x".into());
        let recv = ClipTextParams::from_params(&p);
        assert_eq!((recv.send, recv.recv, recv.sensitive), (false, true, true));
        p.insert("dir".into(), "sideways".into());
        assert_eq!(ClipTextParams::from_params(&p).direction(), None);

        let s = SessionCaps::negotiate(Some(&both), Some(&recv), true, true);
        assert!(s.send && !s.recv && s.peer_accepts_sensitive && s.pull && s.clip_text());
        let s = SessionCaps::negotiate(Some(&both), None, true, true);
        assert!(!s.clip_text());
        let s = SessionCaps::negotiate(Some(&recv), Some(&recv), true, false);
        assert!(!s.clip_text() && !s.pull);

        let cap = recv.to_capability().unwrap();
        assert_eq!(cap.name, CAP_CLIP_TEXT);
        assert_eq!(ClipTextParams::from_capabilities(&[cap]), Some(recv));
        for mode in [RecvMode::Auto, RecvMode::Ask] {
            let pol = PeerPolicy {
                send: SendMode::Never,
                recv: mode,
                send_sensitive: true,
                recv_sensitive: true,
            };
            assert_eq!(pol.advertised(), Some(recv));
        }
        let by_hand = PeerPolicy {
            send: SendMode::Manual,
            recv: RecvMode::Ask,
            ..PeerPolicy::default()
        };
        assert_eq!(by_hand.advertised(), Some(both));
        let off = PeerPolicy {
            send: SendMode::Never,
            recv: RecvMode::Never,
            ..PeerPolicy::default()
        };
        assert_eq!(off.advertised(), None);
    }
}
