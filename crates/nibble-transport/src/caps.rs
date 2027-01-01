// SPDX-License-Identifier: GPL-3.0-or-later
//! The effective capability set of a session (docs/protocol/08 §8.3).
//!
//! The transport needs it for the stream kinds (`CLIP_PAYLOAD` needs `clip.pull`) and hands it
//! to the layer above; the meaning of `clip.text` params for sync is `nibble-sync`'s
//! (`SessionCaps::negotiate`), which gets both advertised lists.

use std::collections::BTreeMap;

use nibble_proto::v1::Capability;

/// `clip.text` (08 §8.2).
pub const CAP_CLIP_TEXT: &str = "clip.text";
/// `clip.image` (08 §8.2).
pub const CAP_CLIP_IMAGE: &str = "clip.image";
/// `clip.pull` (08 §8.2): `ClipRequest` / `CLIP_PAYLOAD` streams.
pub const CAP_CLIP_PULL: &str = "clip.pull";

/// `file.push` (08 §8.2): the file messages and `FILE` streams.
pub const CAP_FILE_PUSH: &str = "file.push";
/// `file.browse` (08 §8.2): `FS_RPC` streams.
pub const CAP_FILE_BROWSE: &str = "file.browse";

/// One effective capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveCap {
    /// The smaller of the two advertised versions.
    pub version: u32,
    /// Our advertised params.
    pub local: BTreeMap<String, String>,
    /// The peer's advertised params.
    pub peer: BTreeMap<String, String>,
}

/// The effective set: capabilities both sides advertised (by name; for duplicated names only
/// the first entry counts, 04 §4.3), with the direction rule of `clip.text`,
/// `clip.image` and `file.push`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EffectiveCaps(BTreeMap<String, EffectiveCap>);

fn first_by_name(caps: &[Capability]) -> BTreeMap<&str, &Capability> {
    let mut map = BTreeMap::new();
    for c in caps {
        map.entry(c.name.as_str()).or_insert(c);
    }
    map
}

/// `(may send, may receive)` of one side's `dir` param: `dir` absent means `both`, an
/// unknown value allows neither (as `nibble-sync` reads it).
fn dir(params: &BTreeMap<String, String>) -> (bool, bool) {
    match params.get("dir").map(String::as_str) {
        None | Some("both") => (true, true),
        Some("send") => (true, false),
        Some("recv") => (false, true),
        Some(_) => (false, false),
    }
}

/// The advertiser of `file.browse` lets the other side look.
fn shares(params: &BTreeMap<String, String>) -> bool {
    params.get("share").is_some_and(|v| v == "1")
}

impl EffectiveCaps {
    /// Compute the effective set from both advertised lists (08 §8.3).
    pub fn negotiate(local: &[Capability], peer: &[Capability]) -> Self {
        let local = first_by_name(local);
        let peer = first_by_name(peer);
        let mut out = BTreeMap::new();
        for (name, l) in &local {
            let Some(p) = peer.get(name) else { continue };
            if [CAP_CLIP_TEXT, CAP_CLIP_IMAGE, CAP_FILE_PUSH].contains(name) {
                let (ls, lr) = dir(&l.params);
                let (ps, pr) = dir(&p.params);
                if !((ls && pr) || (ps && lr)) {
                    continue;
                }
            }
            if *name == CAP_FILE_BROWSE && !(shares(&l.params) || shares(&p.params)) {
                continue;
            }
            out.insert(
                (*name).to_owned(),
                EffectiveCap {
                    version: l.version.min(p.version),
                    local: l.params.clone().into_iter().collect(),
                    peer: p.params.clone().into_iter().collect(),
                },
            );
        }
        Self(out)
    }

    /// The effective capability `name`.
    pub fn get(&self, name: &str) -> Option<&EffectiveCap> {
        self.0.get(name)
    }

    /// Is `name` effective?
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// Names of the effective capabilities.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// `CLIP_PAYLOAD` streams are negotiated.
    pub fn pull(&self) -> bool {
        self.contains(CAP_CLIP_PULL)
    }

    /// `(we may offer files, the peer may offer files)`.
    pub fn files(&self) -> (bool, bool) {
        let Some(c) = self.get(CAP_FILE_PUSH) else {
            return (false, false);
        };
        let (ls, lr) = dir(&c.local);
        let (ps, pr) = dir(&c.peer);
        (ls && pr, ps && lr)
    }

    /// `(we may look through the peer's shared folders, the peer may look through ours)`.
    pub fn browse(&self) -> (bool, bool) {
        self.get(CAP_FILE_BROWSE)
            .map_or((false, false), |c| (shares(&c.peer), shares(&c.local)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(name: &str, version: u32, params: &[(&str, &str)]) -> Capability {
        Capability {
            name: name.into(),
            version,
            params: params
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
        }
    }

    #[test]
    fn intersection_min_version_first_entry() {
        let local = [
            cap("clip.text", 2, &[]),
            cap("clip.pull", 1, &[]),
            cap("x.y", 1, &[]),
        ];
        let peer = [
            cap("clip.text", 1, &[("dir", "recv")]),
            cap("clip.text", 9, &[]),
            cap("clip.pull", 3, &[]),
            cap("unknown.z", 1, &[]),
        ];
        let e = EffectiveCaps::negotiate(&local, &peer);
        assert_eq!(e.names().collect::<Vec<_>>(), ["clip.pull", "clip.text"]);
        let t = e.get("clip.text").unwrap();
        assert_eq!(t.version, 1);
        assert_eq!(t.peer.get("dir").map(String::as_str), Some("recv"));
        assert_eq!(e.get("clip.pull").unwrap().version, 1);
        assert!(e.pull());
    }

    #[test]
    fn file_directions() {
        let files = |l: &str, p: &str| {
            EffectiveCaps::negotiate(
                &[cap("file.push", 1, &[("dir", l)])],
                &[cap("file.push", 1, &[("dir", p)])],
            )
            .files()
        };
        assert_eq!(files("both", "both"), (true, true));
        assert_eq!(files("send", "both"), (true, false));
        assert_eq!(files("both", "send"), (false, true));
        assert_eq!(files("send", "send"), (false, false));
        assert_eq!(files("both", "sideways"), (false, false));
        assert_eq!(EffectiveCaps::default().files(), (false, false));
    }

    #[test]
    fn browse_directions() {
        let browse = |l: &[(&str, &str)], p: &[(&str, &str)]| {
            let e =
                EffectiveCaps::negotiate(&[cap("file.browse", 1, l)], &[cap("file.browse", 1, p)]);
            assert_eq!(e.contains("file.browse"), e.browse() != (false, false));
            e.browse()
        };
        let (yes, no) = ([("share", "1")], [("share", "0")]);
        assert_eq!(browse(&no, &no), (false, false));
        assert_eq!(browse(&yes, &no), (false, true));
        assert_eq!(browse(&no, &yes), (true, false));
        assert_eq!(browse(&yes, &yes), (true, true));
        // Nothing but `1` shares.
        assert_eq!(browse(&[], &[("share", "true")]), (false, false));
        assert_eq!(EffectiveCaps::default().browse(), (false, false));
    }

    #[test]
    fn clip_text_needs_a_direction() {
        let both = |d: &str| {
            EffectiveCaps::negotiate(
                &[cap("clip.text", 1, &[("dir", "send")])],
                &[cap("clip.text", 1, &[("dir", d)])],
            )
            .contains("clip.text")
        };
        assert!(both("recv"));
        assert!(both("both"));
        assert!(!both("send"));
        assert!(!both("sideways"));
        // Unknown params are ignored.
        let e = EffectiveCaps::negotiate(
            &[cap("clip.text", 1, &[("zz", "1")])],
            &[cap("clip.text", 1, &[])],
        );
        assert!(e.contains("clip.text"));
        assert!(!e.pull());
    }
}
