// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured inputs for the sync targets: a receiver (engine) driven by arbitrary event
//! sequences, and the pure `check_offer` / `check_data` functions on arbitrary receiver state.
//!
//! The invariants (docs/protocol/05 §5.5, §5.7):
//! - an offer whose `id.origin` is not the authenticated sender, or is the receiver itself, is
//!   never applied;
//! - every `SendOffer` and every served payload is an own item: `id.origin == local`, its
//!   counter was persisted first, and its content is something the local clipboard produced
//!   (never received data);
//! - an applied item is from the peer that sent it, is newer than the current item and is
//!   written at most once;
//! - a peer set to *by hand* is offered and served only what was sent by hand, also later, and a
//!   peer set to *ask* writes nothing: its item is held until it is taken.

use std::collections::{BTreeMap, HashMap, HashSet};

use arbitrary::Arbitrary;
use nibble_proto::v1::{
    AckStatus, ClipAck, ClipItemId as WireId, ClipOffer, ClipRep, ClipRequest, ClipSource, Limits,
    Sensitivity,
};
use nibble_proto::validate::{self, EffectiveLimits};
use nibble_sync::engine::{LocalClip, OwnItem};
use nibble_sync::policy::TEXT_MIME;
use nibble_sync::receive::{
    CurrentItem, OfferCheck, Reason, ReceiverView, check_data, check_offer,
};
use nibble_sync::{
    ClipData, ClipItemId, Config, ContentHash, DeviceId, Engine, Hlc, ImageCaps, ImageFormat,
    Output, PeerPolicy, PersistentState, RecvMode, SeenSet, SendMode, SessionCaps, Stamp, Time,
};

use crate::content_hash;

/// Fixed wall clock origin of the scenarios, Unix ms.
const BASE_WALL_MS: u64 = 1_765_000_000_000;
/// Events per scenario: below the seen-set capacity (256), so an id applied twice is a bug and
/// not an eviction.
const MAX_STEPS: usize = 120;

const LOCAL: DeviceId = DeviceId([0xA0; 16]);
const OTHER: DeviceId = DeviceId([0x77; 16]);

fn peer(i: u8) -> DeviceId {
    DeviceId([0x10 + i % 4; 16])
}

type Hasher = fn(&str, &[u8]) -> [u8; 32];

/// Whose id an offer carries.
#[derive(Arbitrary, Debug, Clone)]
pub enum OriginSel {
    Sender,
    Local,
    Other,
    /// Not 16 bytes (malformed).
    Bytes(Vec<u8>),
}

#[derive(Arbitrary, Debug, Clone)]
pub enum HlcSel {
    Zero,
    /// Wall clock plus an offset (scaled to cross the 60 s drift bound).
    Near {
        off: i32,
        scale: u8,
        logical: u16,
    },
    Raw(u64),
}

#[derive(Arbitrary, Debug, Clone)]
pub enum MimeSel {
    Text,
    /// `image/png`; the data gets the signature it must start with if `signed`.
    Png {
        signed: bool,
    },
    /// `TEXT/PLAIN;charset=UTF-8`: right type, non-canonical form.
    TextUpper,
    Other(String),
}

#[derive(Arbitrary, Debug, Clone)]
pub enum HashSel {
    Correct,
    Flipped,
    Length(u8),
}

#[derive(Arbitrary, Debug, Clone)]
pub struct RepSpec {
    pub mime: MimeSel,
    pub data: Vec<u8>,
    pub text_data: Option<String>,
    /// Added to the real size (so the declared size can disagree with the data).
    pub size_delta: i8,
    pub zero_size: bool,
    pub hash: HashSel,
    pub inline: bool,
}

#[derive(Arbitrary, Debug, Clone)]
pub struct OfferSpec {
    pub origin: OriginSel,
    pub counter: u8,
    pub hlc: HlcSel,
    pub reps: Vec<RepSpec>,
    /// `content_hash` differs from `reps[0].hash`.
    pub top_hash_wrong: bool,
    pub sensitivity: u8,
    pub ttl: u32,
    pub source: u8,
}

/// An offer given as a spec, or as wire bytes.
#[derive(Arbitrary, Debug, Clone)]
pub enum OfferInput {
    Spec(OfferSpec),
    Raw(Vec<u8>),
}

const PNG: &str = "image/png";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Data of the rep the receiver selects, if any, for answering a pull.
fn spec_data(spec: &OfferSpec) -> Option<Vec<u8>> {
    let find = |png: bool| {
        spec.reps.iter().find(|r| match r.mime {
            MimeSel::Text => !png,
            MimeSel::Png { .. } => png,
            _ => false,
        })
    };
    find(false).or_else(|| find(true)).map(rep_data)
}

fn rep_data(r: &RepSpec) -> Vec<u8> {
    let data = match &r.text_data {
        Some(t) => t.as_bytes().to_vec(),
        None => r.data.clone(),
    };
    match r.mime {
        MimeSel::Png { signed: true } => [PNG_SIGNATURE, &data].concat(),
        _ => data,
    }
}

impl OfferInput {
    fn build(&self, sender: DeviceId, wall_ms: u64) -> ClipOffer {
        match self {
            OfferInput::Raw(bytes) => prost::Message::decode(&bytes[..]).unwrap_or_default(),
            OfferInput::Spec(s) => s.build(sender, wall_ms),
        }
    }
}

impl OfferSpec {
    fn build(&self, sender: DeviceId, wall_ms: u64) -> ClipOffer {
        let origin = match &self.origin {
            OriginSel::Sender => sender.0.to_vec(),
            OriginSel::Local => LOCAL.0.to_vec(),
            OriginSel::Other => OTHER.0.to_vec(),
            OriginSel::Bytes(b) => b.clone(),
        };
        let hlc = match &self.hlc {
            HlcSel::Zero => 0,
            HlcSel::Near {
                off,
                scale,
                logical,
            } => {
                let k = [1i64, 100, 1000][usize::from(*scale) % 3];
                let ms = i64::try_from(wall_ms)
                    .unwrap_or(0)
                    .saturating_add(i64::from(*off) * k)
                    .max(0);
                Hlc::new(ms as u64, *logical).0
            }
            HlcSel::Raw(v) => *v,
        };
        let reps: Vec<ClipRep> = self
            .reps
            .iter()
            .take(6)
            .map(|r| {
                let mime = match &r.mime {
                    MimeSel::Text => TEXT_MIME.to_owned(),
                    MimeSel::Png { .. } => PNG.to_owned(),
                    MimeSel::TextUpper => TEXT_MIME.to_uppercase(),
                    MimeSel::Other(m) => m.clone(),
                };
                let data = rep_data(r);
                let mut hash = content_hash(&mime, &data).to_vec();
                match r.hash {
                    HashSel::Correct => {}
                    HashSel::Flipped => hash[0] ^= 1,
                    HashSel::Length(n) => hash.resize(usize::from(n % 40), 7),
                }
                let size = if r.zero_size {
                    0
                } else {
                    (data.len() as u64).saturating_add_signed(i64::from(r.size_delta))
                };
                ClipRep {
                    mime,
                    size,
                    hash,
                    inline_data: r.inline.then_some(data),
                }
            })
            .collect();
        let mut content_hash = reps.first().map(|r| r.hash.clone()).unwrap_or_default();
        if self.top_hash_wrong {
            content_hash.push(0);
        }
        ClipOffer {
            id: Some(WireId {
                origin,
                counter: u64::from(self.counter),
            }),
            hlc,
            content_hash,
            reps,
            sensitivity: i32::from(self.sensitivity % 4),
            ttl_seconds: self.ttl,
            source: i32::from(self.source % 6),
        }
    }
}

#[derive(Arbitrary, Debug, Clone, Copy)]
pub struct LimSpec {
    pub max_clip_bytes: u16,
    pub max_inline_bytes: u16,
    pub rate: u8,
    pub burst: u8,
}

impl LimSpec {
    fn limits(&self) -> EffectiveLimits {
        EffectiveLimits::from_wire(Some(&Limits {
            max_clip_bytes: u64::from(self.max_clip_bytes) * 8,
            max_inline_bytes: u32::from(self.max_inline_bytes),
            max_offer_rate: u32::from(self.rate),
            max_offer_burst: u32::from(self.burst),
        }))
    }
}

#[derive(Arbitrary, Debug, Clone, Copy)]
pub struct CapsSpec(u8);

impl CapsSpec {
    fn caps(self) -> SessionCaps {
        // Images need `clip.pull`, as `SessionCaps::with_images` has it.
        let pull = self.0 & 8 != 0;
        SessionCaps {
            send: self.0 & 1 != 0,
            recv: self.0 & 2 != 0,
            peer_accepts_sensitive: self.0 & 4 != 0,
            pull,
            image: ImageCaps {
                send_max: (pull && self.0 & 16 != 0).then_some(1 << u32::from(self.0 >> 6 << 2)),
                recv: pull && self.0 & 32 != 0,
                peer_accepts_sensitive: self.0 & 4 != 0,
            },
        }
    }
}

#[derive(Arbitrary, Debug, Clone, Copy)]
pub struct PolicySpec(u8);

impl PolicySpec {
    fn policy(self) -> PeerPolicy {
        PeerPolicy {
            send: match self.0 & 0b1_0001 {
                0b0_0001 => SendMode::Auto,
                0b1_0001 => SendMode::Manual,
                _ => SendMode::Never,
            },
            recv: match self.0 & 0b10_0010 {
                0b00_0010 => RecvMode::Auto,
                0b10_0010 => RecvMode::Ask,
                _ => RecvMode::Never,
            },
            send_sensitive: self.0 & 4 != 0,
            recv_sensitive: self.0 & 8 != 0,
        }
    }
}

#[derive(Arbitrary, Debug, Clone)]
pub enum PullData {
    Fail,
    Matching,
    Wrong(Vec<u8>),
}

#[derive(Arbitrary, Debug, Clone)]
pub enum Ev {
    SetPolicy {
        peer: u8,
        policy: PolicySpec,
    },
    RemovePeer {
        peer: u8,
    },
    Connect {
        peer: u8,
        caps: CapsSpec,
        limits: LimSpec,
    },
    Update {
        peer: u8,
        caps: CapsSpec,
        limits: LimSpec,
    },
    Disconnect {
        peer: u8,
    },
    Local {
        text: String,
        invalid_utf8: bool,
        sensitivity: u8,
        own_write: bool,
        /// Copy it as a PNG (with the signature unless `invalid_utf8`).
        image: bool,
        by_hand: bool,
    },
    /// Take (or discard) what this peer sent and waits.
    Take {
        peer: u8,
        discard: bool,
    },
    SetMaxImage {
        max: u16,
    },
    Offer {
        peer: u8,
        offer: OfferInput,
    },
    /// An ack for the latest offered item (or a made-up one).
    Ack {
        peer: u8,
        latest: bool,
        status: u8,
        counter: u8,
    },
    Request {
        peer: u8,
        latest: bool,
        text_mime: bool,
        transfer_id: u8,
        offset: bool,
    },
    Pull {
        peer: u8,
        pick: u8,
        data: PullData,
        transfer_id: Option<u8>,
    },
    Tick,
    Direct(Box<DirectCase>),
}

#[derive(Arbitrary, Debug, Clone)]
pub struct Step {
    pub dt_ms: u16,
    /// Extra seconds on top of `dt_ms` (reaches TTLs and the 10 minute item age).
    pub jump_s: Option<u16>,
    pub ev: Ev,
}

#[derive(Arbitrary, Debug)]
pub struct Scenario {
    pub receive_limits: LimSpec,
    pub max_send_bytes: u16,
    pub max_image_bytes: u16,
    pub sensitive_ttl: u8,
    pub start_counter: u16,
    pub steps: Vec<Step>,
}

/// `check_offer` / `check_data` on arbitrary receiver state, without an engine.
#[derive(Arbitrary, Debug, Clone)]
pub struct DirectCase {
    pub sender: u8,
    pub sender_is_local: bool,
    pub offer: OfferInput,
    pub rate_ok: bool,
    pub recv_allowed: bool,
    pub image_recv_allowed: bool,
    pub max_image_bytes: u16,
    pub accept_sensitive: bool,
    pub limits: LimSpec,
    pub wall_skew: i16,
    pub seen: Vec<(u8, u8)>,
    pub current: Option<(OriginSel, u8, HlcSel, bool)>,
    pub data: PullData,
}

struct ModelPeer {
    policy: PeerPolicy,
    caps: Option<SessionCaps>,
    /// It was set to by hand: automatic items up to this counter are never for it.
    withheld: u64,
}

struct Harness {
    e: Engine<Hasher>,
    mono: u64,
    persisted: u64,
    last_own_counter: u64,
    by_hand: HashSet<u64>,
    model: BTreeMap<DeviceId, ModelPeer>,
    local_data: HashSet<Vec<u8>>,
    local_hashes: HashSet<[u8; 32]>,
    applied: HashSet<ClipItemId>,
    pending_pulls: Vec<(DeviceId, u64)>,
    last_offer_data: HashMap<DeviceId, Vec<u8>>,
    latest_offered: HashMap<DeviceId, WireId>,
}

/// What the call that produced the outputs was, for the origin checks.
#[derive(Clone, Copy)]
enum Trigger {
    Offer(DeviceId),
    Pull(DeviceId),
    /// The user took the held item of this device.
    Take(DeviceId),
    Other,
}

impl Harness {
    fn time(&self) -> Time {
        Time {
            wall_ms: BASE_WALL_MS + self.mono,
            mono_ms: self.mono,
        }
    }

    fn model(&mut self, p: DeviceId) -> &mut ModelPeer {
        self.model.entry(p).or_insert(ModelPeer {
            policy: PeerPolicy::default(),
            caps: None,
            withheld: 0,
        })
    }

    /// The peer may have this own item now.
    fn check_mode(&mut self, p: DeviceId, counter: u64) {
        let by_hand = self.by_hand.contains(&counter);
        let m = self.model(p);
        let withheld = m.withheld;
        match m.policy.send {
            SendMode::Auto => assert!(by_hand || counter > withheld, "kept for later"),
            SendMode::Manual => assert!(by_hand, "automatic item for a by-hand peer"),
            SendMode::Never => panic!("sent without send grant"),
        }
    }

    fn check(&mut self, trigger: Trigger, outs: Vec<Output>) {
        for out in outs {
            match out {
                Output::Persist(p) => {
                    assert!(
                        p.counter_reserved >= self.persisted,
                        "persisted counter went back"
                    );
                    self.persisted = p.counter_reserved;
                }
                Output::SendOffer { peer, offer } => {
                    let id = offer.id.as_ref().expect("own offer has an id");
                    assert_eq!(id.origin, LOCAL.0, "offered an item of another origin");
                    assert_ne!(peer, LOCAL);
                    assert!(
                        id.counter <= self.persisted,
                        "offer before its counter was persisted"
                    );
                    assert!(id.counter >= 1);
                    assert!(
                        <[u8; 32]>::try_from(&offer.content_hash[..])
                            .is_ok_and(|h| self.local_hashes.contains(&h)),
                        "offered content that no local clipboard change produced"
                    );
                    validate::clip_offer(&offer).expect("own offers are structurally valid");
                    assert_eq!(offer.reps.len(), 1);
                    let rep = &offer.reps[0];
                    let image = rep.mime == PNG;
                    let m = self.model(peer);
                    let (caps, policy) = (m.caps, m.policy);
                    let send = caps.is_some_and(|c| {
                        if image {
                            c.pull && c.image.send_max.is_some_and(|max| rep.size <= max)
                        } else {
                            c.send
                        }
                    });
                    assert!(send && policy.send.is_on(), "offered without send grant");
                    assert!(!image || rep.inline_data.is_none(), "inline image");
                    if offer.sensitivity != Sensitivity::Normal as i32 {
                        let acc = m.caps.is_some_and(|c| c.peer_accepts_sensitive);
                        assert!(policy.send_sensitive && acc, "sensitive item offered");
                    }
                    let id = id.clone();
                    self.check_mode(peer, id.counter);
                    self.latest_offered.insert(peer, id);
                }
                Output::ServePull { peer, id, data, .. } => {
                    assert_eq!(id.origin, LOCAL, "served an item of another origin");
                    self.check_mode(peer, id.counter);
                    assert!(
                        self.local_data.contains(data.as_bytes()),
                        "served non-local data"
                    );
                }
                Output::SendRequest { peer, request } => {
                    let id = request.id.as_ref().expect("request id");
                    assert_eq!(
                        id.origin, peer.0,
                        "pull from a device that is not the origin"
                    );
                    self.pending_pulls.push((peer, request.transfer_id));
                }
                Output::WriteClipboard(item) => {
                    assert_ne!(item.id.origin, LOCAL, "applied an item of our own origin");
                    match trigger {
                        Trigger::Offer(p) | Trigger::Pull(p) | Trigger::Take(p) => {
                            assert_eq!(item.id.origin, p, "applied an item of a third device");
                            assert_ne!(p, LOCAL, "applied an offer from ourselves");
                        }
                        Trigger::Other => panic!("clipboard written without an offer"),
                    }
                    if let Trigger::Offer(p) | Trigger::Pull(p) = trigger {
                        let mode = self.model(p).policy.recv;
                        assert_eq!(mode, RecvMode::Auto, "written without a question");
                    }
                    if let Trigger::Offer(p) = trigger {
                        let m = self.model(p);
                        let recv = m.caps.is_some_and(|c| {
                            if item.mime == PNG {
                                c.image.recv
                            } else {
                                c.recv
                            }
                        });
                        assert!(recv);
                        assert!(!item.sensitive || m.policy.recv_sensitive);
                    }
                    check_content(&item.mime, item.data.as_bytes());
                    assert!(self.applied.insert(item.id), "item applied twice");
                }
                Output::SendAck { peer, ack } => {
                    if ack.status == AckStatus::Applied as i32 {
                        assert!(
                            matches!(trigger, Trigger::Offer(p) | Trigger::Pull(p) if p == peer)
                        );
                    }
                }
                Output::SendError { .. } | Output::CancelPull { .. } => {}
                Output::ClearClipboard { .. } | Output::HeldChanged => {}
                Output::Event(ev) => {
                    if let nibble_sync::Event::LocalItemCreated { id, .. } = ev {
                        assert_eq!(id.origin, LOCAL);
                        assert!(
                            id.counter > self.last_own_counter,
                            "own counter not increasing"
                        );
                        self.last_own_counter = id.counter;
                    }
                    let _ = format!("{ev:?}");
                }
            }
        }
    }

    fn step(&mut self, s: &Step) {
        self.mono += u64::from(s.dt_ms) + s.jump_s.map_or(0, |j| u64::from(j) * 1000);
        let t = self.time();
        match &s.ev {
            Ev::SetPolicy { peer: p, policy } => {
                let p = peer(*p);
                let policy = policy.policy();
                let outs = self.e.set_peer_policy(p, policy);
                let last = self.last_own_counter;
                let m = self.model(p);
                if m.policy.send == SendMode::Manual && policy.send != SendMode::Manual {
                    m.withheld = last;
                }
                m.policy = policy;
                self.check(Trigger::Other, outs);
            }
            Ev::RemovePeer { peer: p } => {
                let p = peer(*p);
                let outs = self.e.remove_peer(&p);
                self.model.remove(&p);
                self.check(Trigger::Other, outs);
            }
            Ev::Connect {
                peer: p,
                caps,
                limits,
            } => {
                let p = peer(*p);
                let caps = caps.caps();
                self.model(p).caps = Some(caps);
                let outs = self.e.peer_connected(p, caps, limits.limits(), t);
                self.check(Trigger::Other, outs);
            }
            Ev::Update {
                peer: p,
                caps,
                limits,
            } => {
                let p = peer(*p);
                let caps = caps.caps();
                if self.model(p).caps.is_some() {
                    self.model(p).caps = Some(caps);
                }
                let outs = self.e.update_session(p, caps, limits.limits());
                self.check(Trigger::Other, outs);
            }
            Ev::Disconnect { peer: p } => {
                let p = peer(*p);
                self.model(p).caps = None;
                let outs = self.e.peer_disconnected(&p);
                self.check(Trigger::Other, outs);
            }
            Ev::Local {
                text,
                invalid_utf8,
                sensitivity,
                own_write,
                image,
                by_hand,
            } => {
                let mut data = text.as_bytes().to_vec();
                if *image && !*invalid_utf8 {
                    data = [PNG_SIGNATURE, &data].concat();
                } else if *invalid_utf8 {
                    data.push(0xff);
                }
                let mime = if *image { PNG } else { TEXT_MIME };
                self.local_data.insert(data.clone());
                self.local_hashes.insert(content_hash(mime, &data));
                let clip = LocalClip {
                    image: image.then_some(ImageFormat::Png),
                    data: ClipData::new(data),
                    sensitivity: Sensitivity::try_from(i32::from(*sensitivity % 3))
                        .unwrap_or(Sensitivity::Normal),
                    source: if *by_hand {
                        ClipSource::Manual
                    } else {
                        ClipSource::Auto
                    },
                    own_write: *own_write,
                };
                let outs = self.e.local_clip(clip, t);
                // Before the check, as the offers follow in the same outputs.
                for out in &outs {
                    if let Output::Event(nibble_sync::Event::LocalItemCreated { id, .. }) = out {
                        if *by_hand {
                            self.by_hand.insert(id.counter);
                        }
                    }
                }
                self.check(Trigger::Other, outs);
            }
            Ev::Take { peer: p, discard } => {
                let p = peer(*p);
                let held = self.e.held().find(|h| h.id.origin == p).map(|h| h.id);
                let Some(id) = held else { return };
                let outs = if *discard {
                    self.e.discard_held(id)
                } else {
                    self.e.take_held(id, t)
                };
                let wrote = outs.iter().any(|o| matches!(o, Output::WriteClipboard(_)));
                assert!(!(*discard && wrote));
                self.check(Trigger::Take(p), outs);
                assert!(self.e.held().all(|h| h.id != id));
            }
            Ev::SetMaxImage { max } => {
                let outs = self.e.set_max_image_bytes(u64::from(*max));
                self.check(Trigger::Other, outs);
            }
            Ev::Offer { peer: p, offer } => {
                let p = peer(*p);
                let wire = offer.build(p, t.wall_ms);
                if let OfferInput::Spec(spec) = offer {
                    if let Some(d) = spec_data(spec) {
                        self.last_offer_data.insert(p, d);
                    }
                }
                let before = self.e.current().map(|c| c.stamp);
                let outs = self.e.on_offer(p, &wire, t);
                let wrote = outs.iter().any(|o| matches!(o, Output::WriteClipboard(_)));
                self.check(Trigger::Offer(p), outs);
                if wrote {
                    let after = self.e.current().expect("applied item is current").stamp;
                    assert!(
                        before.is_none_or(|b| after > b),
                        "applied an item that is not newer"
                    );
                }
            }
            Ev::Ack {
                peer: p,
                latest,
                status,
                counter,
            } => {
                let p = peer(*p);
                let id = match (*latest, self.latest_offered.get(&p)) {
                    (true, Some(id)) => id.clone(),
                    _ => WireId {
                        origin: LOCAL.0.to_vec(),
                        counter: u64::from(*counter),
                    },
                };
                let ack = ClipAck {
                    id: Some(id),
                    status: i32::from(*status % 10),
                };
                let outs = self.e.on_ack(p, &ack, t);
                self.check(Trigger::Other, outs);
            }
            Ev::Request {
                peer: p,
                latest,
                text_mime,
                transfer_id,
                offset,
            } => {
                let p = peer(*p);
                let id = match (*latest, self.latest_offered.get(&p)) {
                    (true, Some(id)) => id.clone(),
                    _ => WireId {
                        origin: LOCAL.0.to_vec(),
                        counter: 1,
                    },
                };
                let req = ClipRequest {
                    id: Some(id),
                    mime: if *text_mime {
                        TEXT_MIME.into()
                    } else {
                        "image/png".into()
                    },
                    transfer_id: u64::from(*transfer_id),
                    offset: u64::from(*offset),
                };
                let outs = self.e.on_request(p, &req, t);
                self.check(Trigger::Other, outs);
            }
            Ev::Pull {
                peer: p,
                pick,
                data,
                transfer_id,
            } => {
                let (p, tid) = match (self.pending_pulls.is_empty(), transfer_id) {
                    (false, None) => {
                        self.pending_pulls[usize::from(*pick) % self.pending_pulls.len()]
                    }
                    (_, Some(t)) => (peer(*p), u64::from(*t)),
                    (true, None) => (peer(*p), 1),
                };
                let data = match data {
                    PullData::Fail => None,
                    PullData::Matching => self.last_offer_data.get(&p).cloned(),
                    PullData::Wrong(d) => Some(d.clone()),
                };
                let before = self.e.current().map(|c| c.stamp);
                let outs = self.e.on_pull_result(p, tid, data, t);
                let wrote = outs.iter().any(|o| matches!(o, Output::WriteClipboard(_)));
                self.check(Trigger::Pull(p), outs);
                if wrote {
                    let after = self.e.current().expect("applied item is current").stamp;
                    assert!(before.is_none_or(|b| after > b), "pulled item is not newer");
                }
            }
            Ev::Tick => {
                let outs = self.e.tick(t);
                self.check(Trigger::Other, outs);
            }
            Ev::Direct(case) => direct(case, t.wall_ms),
        }
        assert!(self.e.seen().len() <= nibble_sync::seen::SEEN_SET_CAPACITY);
        let held: Vec<DeviceId> = self.e.held().map(|h| h.id.origin).collect();
        assert!(held.iter().collect::<HashSet<_>>().len() == held.len());
        for p in held {
            assert!(self.model(p).policy.recv.is_on(), "held for a refused peer");
        }
        let _ = format!("{:?}", self.e.persistent_state());
    }
}

/// Run a scenario; panics (the fuzzer's finding) on any broken invariant.
pub fn run(sc: &Scenario) {
    let mut cfg = Config::new(LOCAL);
    cfg.receive_limits = sc.receive_limits.limits();
    cfg.max_send_bytes = u64::from(sc.max_send_bytes) * 4;
    cfg.max_image_bytes = u64::from(sc.max_image_bytes) * 4;
    cfg.sensitive_ttl_seconds = u32::from(sc.sensitive_ttl);
    let start = u64::from(sc.start_counter);
    let persisted = PersistentState {
        counter_reserved: start,
        hlc: Hlc::default(),
    };
    let mut h = Harness {
        e: Engine::new(cfg, content_hash as Hasher, persisted),
        mono: 0,
        persisted: start,
        last_own_counter: start,
        by_hand: HashSet::new(),
        model: BTreeMap::new(),
        local_data: HashSet::new(),
        local_hashes: HashSet::new(),
        applied: HashSet::new(),
        pending_pulls: Vec::new(),
        last_offer_data: HashMap::new(),
        latest_offered: HashMap::new(),
    };
    for s in sc.steps.iter().take(MAX_STEPS) {
        h.step(s);
    }
    let _ = h.e.latest_own().map(OwnItem::id);
}

/// What an applied item must look like.
fn check_content(mime: &str, data: &[u8]) {
    if mime == PNG {
        assert!(data.starts_with(PNG_SIGNATURE));
    } else {
        assert_eq!(mime, TEXT_MIME);
        assert!(std::str::from_utf8(data).is_ok());
    }
}

fn origin_id(sel: &OriginSel, sender: DeviceId) -> DeviceId {
    match sel {
        OriginSel::Sender => sender,
        OriginSel::Local => LOCAL,
        OriginSel::Other => OTHER,
        OriginSel::Bytes(b) => DeviceId::from_slice(b).unwrap_or(OTHER),
    }
}

/// `check_offer` and `check_data` on arbitrary receiver state.
fn direct(case: &DirectCase, wall_ms: u64) {
    let sender = if case.sender_is_local {
        LOCAL
    } else {
        peer(case.sender)
    };
    let mut seen = SeenSet::new();
    for (o, c) in &case.seen {
        seen.insert(ClipItemId {
            origin: peer(*o),
            counter: u64::from(*c),
        });
    }
    let current = case.current.as_ref().map(|(o, c, h, same)| {
        let origin = origin_id(o, sender);
        let hlc = match h {
            HlcSel::Zero => Hlc(1),
            HlcSel::Near { off, logical, .. } => {
                Hlc::new(wall_ms.saturating_add_signed(i64::from(*off)), *logical)
            }
            HlcSel::Raw(v) => Hlc(*v),
        };
        CurrentItem {
            id: ClipItemId {
                origin,
                counter: u64::from(*c),
            },
            stamp: Stamp { hlc, origin },
            hash: ContentHash(if *same { [1; 32] } else { [2; 32] }),
        }
    });
    let view_wall = wall_ms.saturating_add_signed(i64::from(case.wall_skew) * 1000);
    let limits = case.limits.limits();
    let view = ReceiverView {
        local: LOCAL,
        sender,
        wall_ms: view_wall,
        current: current.as_ref(),
        seen: &seen,
        rate_ok: case.rate_ok,
        recv_allowed: case.recv_allowed,
        accept_sensitive: case.accept_sensitive,
        limits,
        image_recv_allowed: case.image_recv_allowed,
        max_image_bytes: u64::from(case.max_image_bytes),
    };
    let offer = case.offer.build(sender, wall_ms);
    let (cand, same) = match check_offer(&view, &offer, &(content_hash as Hasher)) {
        OfferCheck::Final(v) => {
            assert_ne!(v.status, AckStatus::Applied, "check_offer cannot apply");
            assert_ne!(v.reason, Reason::Applied);
            let _ = (v.reason.check(), format!("{v:?}"));
            return;
        }
        OfferCheck::BadRequest(e) => {
            assert!(!e.has_valid_id());
            return;
        }
        OfferCheck::SameContent(c) => (c, true),
        OfferCheck::NeedData(c) => (c, false),
    };
    // Every candidate survived checks 1-10.
    assert_eq!(cand.id.origin, sender, "candidate with a foreign origin");
    assert_ne!(sender, LOCAL, "candidate reflected to its origin");
    let image = cand.image.is_some();
    assert!(case.rate_ok);
    assert!(if image {
        case.image_recv_allowed && cand.inline.is_none()
    } else {
        case.recv_allowed
    });
    assert!(!seen.contains(&cand.id));
    assert!(cand.stamp.hlc.ahead_of(view_wall).is_none());
    assert!(!cand.sensitive || case.accept_sensitive);
    if image {
        assert!(cand.size <= u64::from(case.max_image_bytes));
        assert_eq!(cand.mime, PNG);
    } else {
        assert!(cand.size <= limits.max_clip_bytes);
        assert_eq!(cand.mime, TEXT_MIME);
    }
    if let Some(cur) = &current {
        assert!(cand.stamp > cur.stamp);
        assert_eq!(same, cur.hash == cand.hash);
    } else {
        assert!(!same);
    }
    if let Some(inline) = &cand.inline {
        assert_eq!(inline.len() as u64, cand.size);
    }
    let data = match (&case.data, &cand.inline) {
        (_, Some(d)) => d.as_bytes().to_vec(),
        (PullData::Wrong(d), None) => d.clone(),
        _ => return,
    };
    let v = check_data(&cand, &data, current.as_ref(), &(content_hash as Hasher));
    if v.status == AckStatus::Applied {
        assert_eq!(data.len() as u64, cand.size);
        assert_eq!(ContentHash(content_hash(&cand.mime, &data)), cand.hash);
        check_content(&cand.mime, &data);
        assert!(current.as_ref().is_none_or(|c| cand.stamp > c.stamp));
    }
}
