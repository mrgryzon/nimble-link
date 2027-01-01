// SPDX-License-Identifier: GPL-3.0-or-later
//! The sans-I/O sync state machine (docs/protocol/05).
//!
//! Inputs are method calls ([`Engine::local_clip`], [`Engine::peer_connected`],
//! [`Engine::on_offer`], [`Engine::on_ack`], [`Engine::on_request`],
//! [`Engine::on_pull_result`], [`Engine::tick`], ...). Each returns the [`Output`]s it caused,
//! which the caller **must execute in order**: in particular [`Output::Persist`] comes before
//! the first offer that uses a newly reserved counter value (05 §5.1).
//!
//! Time is an input ([`Time`]): `wall_ms` (Unix ms) drives the HLC and the drift bound;
//! `mono_ms` (any monotonic clock) drives rate limits, item age and TTLs.
//!
//! Direct-only sync: offers are built only from [`OwnItem`], which only
//! [`Engine::local_clip`] creates and whose origin is always the local device. Received items
//! are different types ([`ReceivedItem`], [`HeldItem`]) and are never stored where offers come from.

use std::collections::{BTreeMap, VecDeque};

use nibble_proto::v1::{
    AckStatus, ClipAck, ClipOffer, ClipRep, ClipRequest, ClipSource, ErrorCode, Sensitivity,
};
use nibble_proto::validate::{self, EffectiveLimits};

use crate::hlc::{Hlc, HlcClock};
use crate::id::{ClipItemId, DeviceId};
use crate::image::{ImageFormat, MAX_IMAGE_BYTES_CEILING, MAX_IMAGE_PULLS};
use crate::lww::Stamp;
use crate::policy::{
    COUNTER_RESERVE_BLOCK, DEFAULT_MAX_SEND_BYTES, DEFAULT_SENSITIVE_TTL_SECONDS,
    LATEST_ITEM_MAX_AGE_MS, MAX_SERVES_PER_SESSION, PeerPolicy, RecvMode, SendMode, SessionCaps,
    TEXT_MIME, contains_pairing_uri, effective_ttl,
};
use crate::rate::TokenBucket;
use crate::receive::{
    Candidate, CurrentItem, OfferCheck, Reason, ReceiverView, adds_to_seen, check_data, check_offer,
};
use crate::seen::SeenSet;
use crate::{ClipData, ContentHash, ContentHasher};

/// How many offered ids a session remembers for matching acks and requests (04 §4.4). Only the
/// latest own item is ever served, so a few are enough to accept late acks.
const OFFERED_MEMORY: usize = 16;
/// Wait at least this long before re-offering an item the peer answered `RATE_LIMITED`.
const RATE_LIMITED_RETRY_MS: u64 = 1000;
/// When to offer the latest own item again after `UNAVAILABLE`, and how often in a session:
/// together with the first offer as often as it is served.
const UNAVAILABLE_RETRY_MS: u64 = 1000;
const UNAVAILABLE_RETRIES: u8 = MAX_SERVES_PER_SESSION - 1;

/// Input time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    /// Wall clock, Unix milliseconds (HLC, drift bound).
    pub wall_ms: u64,
    /// Monotonic milliseconds (rates, ages, TTLs).
    pub mono_ms: u64,
}

/// Local settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// This device's ID.
    pub local: DeviceId,
    /// Our receive limits, as advertised in `Hello.limits` (05 §5.5 checks 1, 2, 8).
    pub receive_limits: EffectiveLimits,
    /// Local copies larger than this are not offered (05 §5.7).
    pub max_send_bytes: u64,
    /// The largest image we send and receive; 0: no images ([`Engine::set_max_image_bytes`]).
    pub max_image_bytes: u64,
    /// TTL of our sensitive items, and the cap for received ones (05 §5.8).
    pub sensitive_ttl_seconds: u32,
    /// Every change of the clipboard is reported to the engine. If not (Android, the daemon), the
    /// current item says nothing about the clipboard, and an offer with the same content is
    /// written again (05 §5.5 check 10), and a local clip is never taken for an echo (05 §5.7).
    pub watches_clipboard: bool,
}

impl Config {
    /// Defaults of 05/07 for device `local`.
    pub fn new(local: DeviceId) -> Self {
        Self {
            local,
            receive_limits: EffectiveLimits::default(),
            max_send_bytes: DEFAULT_MAX_SEND_BYTES,
            max_image_bytes: 0,
            sensitive_ttl_seconds: DEFAULT_SENSITIVE_TTL_SECONDS,
            watches_clipboard: true,
        }
    }
}

/// State to persist (05 §5.1, §5.3). `counter_reserved` must be on disk before any offer that
/// follows the [`Output::Persist`] carrying it; `hlc` may be saved lazily (any time, from
/// [`Engine::persistent_state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PersistentState {
    /// Every counter value up to this one may have been used.
    pub counter_reserved: u64,
    /// The HLC value `L`.
    pub hlc: Hlc,
}

/// A local clipboard change, as reported by the platform backend (05 §5.7).
#[derive(Clone, PartialEq, Eq)]
pub struct LocalClip {
    /// `None`: `data` is text (`text/plain;charset=utf-8`), else an image of this format.
    pub image: Option<ImageFormat>,
    /// The bytes.
    pub data: ClipData,
    /// Platform sensitivity hint (05 §5.8).
    pub sensitivity: Sensitivity,
    /// How the change was captured.
    pub source: ClipSource,
    /// The change is our own write (backend source identity or the marker MIME, 05 §5.9).
    pub own_write: bool,
}

impl std::fmt::Debug for LocalClip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalClip")
            .field("image", &self.image)
            .field("data", &self.data)
            .field("sensitivity", &self.sensitivity)
            .field("source", &self.source)
            .field("own_write", &self.own_write)
            .finish()
    }
}

impl LocalClip {
    /// A normal, automatically captured text change.
    pub fn text(data: impl Into<Vec<u8>>) -> Self {
        Self {
            image: None,
            data: ClipData::new(data.into()),
            sensitivity: Sensitivity::Normal,
            source: ClipSource::Auto,
            own_write: false,
        }
    }

    /// A normal, automatically captured image change.
    pub fn image(format: ImageFormat, data: impl Into<std::sync::Arc<[u8]>>) -> Self {
        Self {
            image: Some(format),
            data: ClipData::new(data),
            sensitivity: Sensitivity::Normal,
            source: ClipSource::Auto,
            own_write: false,
        }
    }
}

/// Why a local change did not become an item (05 §5.7, 5.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalSkip {
    /// Empty content.
    Empty,
    /// Our own write.
    OwnWrite,
    /// Not valid UTF-8 text.
    NotText,
    /// An image whose bytes do not start like its format.
    NotImage,
    /// An image, and images are not synced here.
    ImagesOff,
    /// Same content as the last applied or written item.
    Echo,
    /// Contains `nibble://pair`.
    PairingUri,
    /// Sensitive, and sending sensitive items is not enabled for any peer.
    Sensitive,
    /// Larger than the local send limit (the user is told).
    TooLarge {
        /// Size in bytes.
        size: u64,
    },
    /// The 64-bit counter is exhausted.
    CounterExhausted,
}

/// Why an own item was not offered to a connected peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotOffered {
    /// Sending to this peer is disabled (grant or effective direction).
    SendDisabled,
    /// The user did not send it by hand, and this peer gets only what is ([`SendMode::Manual`]).
    /// Reported once, until the mode is changed: it happens at every copy.
    ByHand,
    /// Sensitive and not enabled on both sides (05 §5.8).
    Sensitive,
    /// Above the peer's limit (`max_clip_bytes`, or `clip.image` `max`).
    TooLarge,
    /// An image, and `clip.image` is not effective with this peer.
    NoImages,
    /// Above the peer's `max_inline_bytes` and `clip.pull` is not effective (08 §8.2).
    NeedsPull,
}

/// Diagnostic events. They carry device IDs, item IDs, sizes, codes and times only, never
/// content or content hashes (07 §7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A local change became a new own item.
    LocalItemCreated {
        /// Its id.
        id: ClipItemId,
        /// The connected peers it is offered to (now, or as soon as their rate limit allows):
        /// those that take this item.
        offered: u32,
    },
    /// A local change was not synced.
    LocalSkipped {
        /// Why.
        reason: LocalSkip,
    },
    /// We sent a final ack for an offer from `peer` (or `Error{BAD_REQUEST}` if `id` is None).
    OfferDecided {
        /// The sender.
        peer: DeviceId,
        /// The offer's id, if valid.
        id: Option<ClipItemId>,
        /// The ack we sent (`Unspecified` for `Error{BAD_REQUEST}`).
        status: AckStatus,
        /// Why.
        reason: Reason,
    },
    /// "Peer clock is ahead": an offer was rejected by the drift bound (05 §5.3).
    PeerClockAhead {
        /// The sender.
        peer: DeviceId,
        /// How far ahead, rounded to seconds.
        skew_secs: u64,
    },
    /// The latest own item was not offered to a connected peer.
    NotOffered {
        /// The peer.
        peer: DeviceId,
        /// The item.
        id: ClipItemId,
        /// Why.
        reason: NotOffered,
    },
    /// A peer acked one of our offers.
    AckReceived {
        /// The peer.
        peer: DeviceId,
        /// The item.
        id: ClipItemId,
        /// Its status.
        status: AckStatus,
    },
    /// A `ClipAck` with an unknown status or an id we did not offer on this session (04 §4.4).
    AckIgnored {
        /// The peer.
        peer: DeviceId,
    },
}

/// A received item to write to the local clipboard, with the receiver flags of 05 §5.9.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedItem {
    /// Its id (`application/x-nibble-origin` marker on Linux).
    pub id: ClipItemId,
    /// The MIME type ([`TEXT_MIME`] or an image's).
    pub mime: String,
    /// The bytes, written unchanged.
    pub data: ClipData,
    /// Set the platform's sensitive flag.
    pub sensitive: bool,
    /// Clear after this many seconds (if still held); 0 = never. The engine emits
    /// [`Output::ClearClipboard`] when it elapses.
    pub ttl_seconds: u32,
}

/// A received item that waits for the user ([`RecvMode::Ask`], 05 §5.5). In memory only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldItem {
    /// Its id; the origin is the peer it came from.
    pub id: ClipItemId,
    /// The format, if it is an image; else it is text.
    pub image: Option<ImageFormat>,
    /// The bytes.
    pub data: ClipData,
    /// Never show it. It is dropped when its TTL is over.
    pub sensitive: bool,
    /// When it arrived (Unix ms).
    pub arrived_ms: u64,
    stamp: Stamp,
    hash: ContentHash,
    /// For the clipboard, once it is taken.
    ttl_seconds: u32,
    /// Monotonic ms.
    drop_at: Option<u64>,
}

impl HeldItem {
    /// For the checks that compare an offer with the current item.
    fn as_current(&self) -> CurrentItem {
        CurrentItem {
            id: self.id,
            stamp: self.stamp,
            hash: self.hash,
        }
    }
}

/// What the caller must do, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// Persist this state before executing the following outputs (05 §5.1).
    Persist(PersistentState),
    /// Send a `ClipOffer` to `peer`. Its `id.origin` is always the local device.
    SendOffer {
        /// The peer.
        peer: DeviceId,
        /// The offer.
        offer: ClipOffer,
    },
    /// Send a `ClipAck` to `peer`.
    SendAck {
        /// The peer.
        peer: DeviceId,
        /// The ack.
        ack: ClipAck,
    },
    /// Send `Error{code}` to `peer`, referencing the message that was just fed in.
    SendError {
        /// The peer.
        peer: DeviceId,
        /// The code (07 §7.5).
        code: ErrorCode,
    },
    /// Send a `ClipRequest` (pull, 05 §5.6). Report the outcome with
    /// [`Engine::on_pull_result`] and the same `transfer_id`.
    SendRequest {
        /// The origin.
        peer: DeviceId,
        /// The request.
        request: ClipRequest,
    },
    /// Abandon a pull we started (reset the stream with `CANCELLED`); no result is expected.
    CancelPull {
        /// The origin.
        peer: DeviceId,
        /// The pull.
        transfer_id: u64,
    },
    /// Serve a pull: open a `CLIP_PAYLOAD` stream with this `transfer_id` and data (03 §3.7).
    ServePull {
        /// The requester.
        peer: DeviceId,
        /// From the request.
        transfer_id: u64,
        /// The item.
        id: ClipItemId,
        /// The data.
        data: ClipData,
    },
    /// Write a received item to the local clipboard.
    WriteClipboard(ReceivedItem),
    /// The TTL of item `id` elapsed: clear the clipboard **only if** it still holds content with
    /// this hash (05 §5.8).
    ClearClipboard {
        /// The item.
        id: ClipItemId,
        /// Its content hash, to compare with the clipboard's.
        hash: ContentHash,
    },
    /// The items that wait for the user changed: read them again ([`Engine::held`]).
    HeldChanged,
    /// A diagnostic event.
    Event(Event),
}

/// An item this device originated. Only [`Engine::local_clip`] creates one, with
/// `origin` = the local device, so every offer built from it is own-origin (05 §5.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnItem {
    id: ClipItemId,
    hlc: Hlc,
    hash: ContentHash,
    size: u64,
    image: Option<ImageFormat>,
    /// Dropped once the item is older than [`LATEST_ITEM_MAX_AGE_MS`] (05 §5.6).
    data: Option<ClipData>,
    sensitivity: Sensitivity,
    ttl_seconds: u32,
    source: ClipSource,
    created_mono: u64,
}

impl OwnItem {
    /// Its id.
    pub fn id(&self) -> ClipItemId {
        self.id
    }

    /// Its HLC.
    pub fn hlc(&self) -> Hlc {
        self.hlc
    }

    fn mime(&self) -> &'static str {
        self.image.map_or(TEXT_MIME, ImageFormat::mime)
    }

    fn sensitive(&self) -> bool {
        self.sensitivity != Sensitivity::Normal
    }

    /// The user sent it on purpose.
    fn explicit(&self) -> bool {
        self.source == ClipSource::Manual
    }

    fn age(&self, t: Time) -> u64 {
        t.mono_ms.saturating_sub(self.created_mono)
    }

    fn offer(&self, inline: bool) -> ClipOffer {
        ClipOffer {
            id: Some(self.id.to_wire()),
            hlc: self.hlc.0,
            content_hash: self.hash.0.to_vec(),
            reps: vec![ClipRep {
                mime: self.mime().to_owned(),
                size: self.size,
                hash: self.hash.0.to_vec(),
                inline_data: if inline {
                    self.data.as_ref().map(|d| d.as_bytes().to_vec())
                } else {
                    None
                },
            }],
            sensitivity: self.sensitivity as i32,
            ttl_seconds: self.ttl_seconds,
            source: self.source as i32,
        }
    }
}

#[derive(Debug)]
struct PendingPull {
    transfer_id: u64,
    candidate: Candidate,
}

#[derive(Debug)]
struct Session {
    caps: SessionCaps,
    limits: EffectiveLimits,
    recv_bucket: TokenBucket,
    send_bucket: TokenBucket,
    offered: VecDeque<ClipItemId>,
    /// The latest own item waits for a send token (or a retry after `RATE_LIMITED`
    /// or `UNAVAILABLE`).
    offer_pending: Option<u64>,
    /// That offer was refused here when its time came; it goes out once it is allowed again.
    offer_refused: bool,
    /// Retries of the latest own item after `UNAVAILABLE`.
    retries: u8,
    /// Serves of the latest own item on this session.
    serves: (Option<ClipItemId>, u8),
    peer_last_transfer_id: u64,
    next_transfer_id: u64,
    pull: Option<PendingPull>,
}

#[derive(Debug)]
struct Peer {
    policy: PeerPolicy,
    /// Own items up to this counter are settled for this peer: it sent a final ack (not
    /// `UNAVAILABLE` / `RATE_LIMITED`), or a newer item that it gets has replaced them.
    settled: u64,
    /// Automatic items up to this counter are not for this peer: they were copied before the
    /// user changed it from [`SendMode::Manual`] to something else.
    withheld: u64,
    /// No item up to this counter is for this peer, not even one sent on purpose: they are from
    /// before it was paired, or before the user changed it from [`SendMode::Never`] to something else.
    stopped: u64,
    /// [`NotOffered::ByHand`] was reported.
    by_hand_told: bool,
    /// Its item that waits for the user.
    held: Option<HeldItem>,
    /// The highest counter of an item of its that was ever held.
    held_max: u64,
    session: Option<Session>,
}

/// Whether `own` may go to a peer now, as an offer or as the answer to a pull (05 §5.7, §5.8):
/// the send mode and the session's direction, and for a sensitive item both opt-ins.
fn may_send(own: &OwnItem, policy: PeerPolicy, caps: SessionCaps) -> Result<(), NotOffered> {
    let (direction, accepts_sensitive) = match own.image {
        None => (caps.send, caps.peer_accepts_sensitive),
        Some(_) => (
            caps.image.send_max.is_some(),
            caps.image.peer_accepts_sensitive,
        ),
    };
    if policy.send == SendMode::Never {
        Err(NotOffered::SendDisabled)
    } else if policy.send == SendMode::Manual && !own.explicit() {
        Err(NotOffered::ByHand)
    } else if !direction {
        Err(match own.image {
            None => NotOffered::SendDisabled,
            Some(_) => NotOffered::NoImages,
        })
    } else if own.sensitive() && !(policy.send_sensitive && accepts_sensitive) {
        Err(NotOffered::Sensitive)
    } else {
        Ok(())
    }
}

impl Peer {
    fn new(policy: PeerPolicy) -> Self {
        Self {
            policy,
            settled: 0,
            withheld: 0,
            stopped: 0,
            by_hand_told: false,
            held: None,
            held_max: 0,
            session: None,
        }
    }

    /// "The latest own item" for this peer, which its mode selects. Everything that offers or
    /// serves goes through here.
    fn latest<'a>(&self, own: &'a OwnItems) -> Option<&'a OwnItem> {
        let any = match self.policy.send {
            SendMode::Manual => None,
            // `Never` is refused later, with its own reason.
            SendMode::Auto | SendMode::Never => own
                .latest
                .as_ref()
                .filter(|o| o.explicit() || o.id.counter > self.withheld),
        };
        any.or(own.explicit.as_ref())
            .filter(|o| o.id.counter > self.stopped)
    }
}

/// The items of this device that can still go out.
#[derive(Debug, Default)]
struct OwnItems {
    latest: Option<OwnItem>,
    /// The latest one that the user sent on purpose: what [`SendMode::Manual`] peers wait for
    /// must survive later copies. Often the same item (the data is shared then).
    explicit: Option<OwnItem>,
}

impl OwnItems {
    /// Drop the data of those that match, so that they are neither offered nor served.
    fn forget(&mut self, matches: impl Fn(&OwnItem) -> bool) {
        for o in [&mut self.latest, &mut self.explicit].into_iter().flatten() {
            if matches(o) {
                o.data = None;
            }
        }
    }
}

/// The sync engine of one device.
#[derive(Debug)]
pub struct Engine<H> {
    cfg: Config,
    hasher: H,
    clock: HlcClock,
    next_counter: u64,
    counter_reserved: u64,
    current: Option<CurrentItem>,
    last_applied: Option<(ContentHash, ClipItemId)>,
    last_written: Option<ContentHash>,
    seen: SeenSet,
    own: OwnItems,
    peers: BTreeMap<DeviceId, Peer>,
    ttl_clear: Option<(ClipItemId, ContentHash, u64)>,
    out: Vec<Output>,
}

/// Why `own` cannot be offered to a connected peer.
fn refusal(own: &OwnItem, policy: PeerPolicy, s: &Session) -> Option<NotOffered> {
    if let Err(reason) = may_send(own, policy, s.caps) {
        Some(reason)
    } else if own.size
        > match own.image {
            None => s.limits.max_clip_bytes,
            Some(_) => s.caps.image.send_max.unwrap_or(0),
        }
    {
        Some(NotOffered::TooLarge)
    } else if own.size > u64::from(s.limits.max_inline_bytes) && !s.caps.pull {
        Some(NotOffered::NeedsPull)
    } else {
        None
    }
}

impl<H: ContentHasher> Engine<H> {
    /// Start from persisted state (all zero on first start).
    pub fn new(cfg: Config, hasher: H, persisted: PersistentState) -> Self {
        Self {
            cfg,
            hasher,
            clock: HlcClock::new(persisted.hlc),
            next_counter: persisted.counter_reserved.saturating_add(1),
            counter_reserved: persisted.counter_reserved,
            current: None,
            last_applied: None,
            last_written: None,
            seen: SeenSet::new(),
            own: OwnItems::default(),
            peers: BTreeMap::new(),
            ttl_clear: None,
            out: Vec::new(),
        }
    }

    /// This device's ID.
    pub fn local(&self) -> DeviceId {
        self.cfg.local
    }

    /// The state to persist lazily (the HLC); see [`PersistentState`].
    pub fn persistent_state(&self) -> PersistentState {
        PersistentState {
            counter_reserved: self.counter_reserved,
            hlc: self.clock.value(),
        }
    }

    /// The current item (05 §5.4).
    pub fn current(&self) -> Option<&CurrentItem> {
        self.current.as_ref()
    }

    /// The latest own item.
    pub fn latest_own(&self) -> Option<&OwnItem> {
        self.own.latest.as_ref()
    }

    /// The items that wait for the user, at most one per peer ([`RecvMode::Ask`]).
    pub fn held(&self) -> impl Iterator<Item = &HeldItem> {
        self.peers.values().filter_map(|p| p.held.as_ref())
    }

    /// Drop the held items that match.
    fn drop_held(&mut self, matches: impl Fn(&HeldItem) -> bool) {
        let mut changed = false;
        for p in self.peers.values_mut() {
            if p.held.as_ref().is_some_and(&matches) {
                p.held = None;
                changed = true;
            }
        }
        if changed {
            self.out.push(Output::HeldChanged);
        }
    }

    /// The user does not want the held item `id`. Nothing happens if it is not there (any more).
    pub fn discard_held(&mut self, id: ClipItemId) -> Vec<Output> {
        self.drop_held(|h| h.id == id);
        self.take()
    }

    /// Nothing is received any more (paused): drop all held items.
    pub fn discard_all_held(&mut self) -> Vec<Output> {
        self.drop_held(|_| true);
        self.take()
    }

    /// Stopped, maybe to start again in another network: nothing would end the time of the held
    /// sensitive items, so they go. The others wait on.
    pub fn discard_sensitive_held(&mut self) -> Vec<Output> {
        self.drop_held(|h| h.sensitive);
        self.take()
    }

    /// The user wants the held item `id` on the clipboard: it is written and becomes the current
    /// item, as of now. Without [`Output::WriteClipboard`] it was not there (any more).
    pub fn take_held(&mut self, id: ClipItemId, t: Time) -> Vec<Output> {
        self.expire_held(t);
        let Some(h) = self
            .peers
            .get_mut(&id.origin)
            .and_then(|p| p.held.take_if(|h| h.id == id))
        else {
            return self.take();
        };
        self.out.push(Output::HeldChanged);
        // The user's action on this device, so newer than everything before it.
        let stamp = Stamp {
            hlc: self.clock.now(t.wall_ms),
            origin: self.cfg.local,
        };
        let item = ReceivedItem {
            id,
            mime: h.image.map_or(TEXT_MIME, ImageFormat::mime).to_owned(),
            data: h.data,
            sensitive: h.sensitive,
            ttl_seconds: h.ttl_seconds,
        };
        self.write(item, stamp, h.hash, t);
        self.take()
    }

    fn expire_held(&mut self, t: Time) {
        self.drop_held(|h| h.drop_at.is_some_and(|at| t.mono_ms >= at));
    }

    /// The seen-set.
    pub fn seen(&self) -> &SeenSet {
        &self.seen
    }

    /// Change the image limit (0: no images). Turning images off drops the data of own
    /// images and the held images, and ends the image pulls that run.
    pub fn set_max_image_bytes(&mut self, max: u64) -> Vec<Output> {
        self.cfg.max_image_bytes = max.min(MAX_IMAGE_BYTES_CEILING);
        if max == 0 {
            self.own.forget(|o| o.image.is_some());
            self.drop_held(|h| h.image.is_some());
            let pulling: Vec<DeviceId> = self.peers.keys().copied().collect();
            for peer in pulling {
                self.cancel_image_pull(peer, None, Reason::ReceiveDisabled);
            }
        }
        self.take()
    }

    /// Ends the image pull from `peer`, if one runs (and, with `newer`, is older than that),
    /// with the ack that `reason` calls for.
    fn cancel_image_pull(&mut self, peer: DeviceId, newer: Option<Stamp>, reason: Reason) {
        let Some(s) = self.peers.get_mut(&peer).and_then(|p| p.session.as_mut()) else {
            return;
        };
        if !s.pull.as_ref().is_some_and(|p| {
            p.candidate.image.is_some() && newer.is_none_or(|n| n > p.candidate.stamp)
        }) {
            return;
        }
        let old = s.pull.take().expect("checked");
        self.out.push(Output::CancelPull {
            peer,
            transfer_id: old.transfer_id,
        });
        let id = old.candidate.id;
        let status = match reason {
            Reason::ReceiveDisabled => AckStatus::RejectedPolicy,
            _ => AckStatus::Unavailable,
        };
        self.finish(peer, Some(id.to_wire()), Some(id), status, reason);
    }

    /// The grants for `peer` (default if unknown).
    pub fn peer_policy(&self, peer: &DeviceId) -> PeerPolicy {
        self.peers.get(peer).map(|p| p.policy).unwrap_or_default()
    }

    fn take(&mut self) -> Vec<Output> {
        std::mem::take(&mut self.out)
    }

    fn event(&mut self, e: Event) {
        self.out.push(Output::Event(e));
    }

    /// Set the grants for `peer` (stored across sessions). If they change what is advertised,
    /// the session layer sends a `CapabilityUpdate` and calls [`Engine::update_session`].
    /// A held item that the new grants do not accept is dropped.
    pub fn set_peer_policy(&mut self, peer: DeviceId, policy: PeerPolicy) -> Vec<Output> {
        let last = self.next_counter - 1;
        let p = self.peers.entry(peer).or_insert_with(|| Peer {
            // Just paired: it gets what is copied from now on.
            stopped: last,
            ..Peer::new(policy)
        });
        if p.policy.send != policy.send {
            p.by_hand_told = false;
            match p.policy.send {
                SendMode::Auto => {}
                SendMode::Manual => p.withheld = last,
                SendMode::Never => p.stopped = last,
            }
        }
        p.policy = policy;
        self.drop_held(|h| {
            h.id.origin == peer && (!policy.recv.is_on() || h.sensitive && !policy.recv_sensitive)
        });
        self.resume_offer(peer);
        self.take()
    }

    /// The grants or capabilities changed: a refused offer may go out now, with the next tick.
    fn resume_offer(&mut self, peer: DeviceId) {
        if let Some(p) = self.peers.get_mut(&peer)
            && let Some(own) = p.latest(&self.own)
            && let Some(s) = p.session.as_mut()
            && s.offer_refused
            && refusal(own, p.policy, s).is_none()
        {
            s.offer_refused = false;
            s.offer_pending = Some(0);
        }
    }

    /// Forget `peer` (unpaired).
    pub fn remove_peer(&mut self, peer: &DeviceId) -> Vec<Output> {
        if self.peers.remove(peer).is_some_and(|p| p.held.is_some()) {
            self.out.push(Output::HeldChanged);
        }
        self.take()
    }

    /// A session with `peer` is established: `caps` from both `Hello`s (08 §8.3), `limits` the
    /// peer's receive limits. Offers the latest own item if the offline-queue rules allow it
    /// (05 §5.7). A previous session with the same peer is replaced.
    pub fn peer_connected(
        &mut self,
        peer: DeviceId,
        caps: SessionCaps,
        limits: EffectiveLimits,
        t: Time,
    ) -> Vec<Output> {
        if peer == self.cfg.local {
            return self.take();
        }
        let own = self.cfg.receive_limits;
        let p = self
            .peers
            .entry(peer)
            .or_insert_with(|| Peer::new(PeerPolicy::default()));
        p.session = Some(Session {
            caps,
            limits,
            recv_bucket: TokenBucket::new(own.max_offer_burst, own.max_offer_rate, t.mono_ms),
            send_bucket: TokenBucket::new(limits.max_offer_burst, limits.max_offer_rate, t.mono_ms),
            offered: VecDeque::new(),
            offer_pending: None,
            offer_refused: false,
            retries: 0,
            serves: (None, 0),
            peer_last_transfer_id: 0,
            next_transfer_id: 1,
            pull: None,
        });
        let queued = p
            .latest(&self.own)
            .is_some_and(|o| !o.sensitive() && o.age(t) <= LATEST_ITEM_MAX_AGE_MS);
        if queued {
            self.try_offer(peer, t);
        }
        self.take()
    }

    /// The effective capabilities or the peer's limits changed during a session
    /// (`CapabilityUpdate`, 08 §8.3).
    pub fn update_session(
        &mut self,
        peer: DeviceId,
        caps: SessionCaps,
        limits: EffectiveLimits,
    ) -> Vec<Output> {
        if let Some(s) = self.peers.get_mut(&peer).and_then(|p| p.session.as_mut()) {
            s.caps = caps;
            s.limits = limits;
        }
        self.resume_offer(peer);
        self.take()
    }

    /// The session with `peer` ended. A pull in progress is dropped without an ack.
    pub fn peer_disconnected(&mut self, peer: &DeviceId) -> Vec<Output> {
        if let Some(p) = self.peers.get_mut(peer) {
            p.session = None;
        }
        self.take()
    }

    /// A local clipboard change (05 §5.7). Creates a new own item and offers it to every
    /// connected peer that may get it, unless one of the 05 §5.7 exclusions holds.
    pub fn local_clip(&mut self, clip: LocalClip, t: Time) -> Vec<Output> {
        match self.admit_local(&clip) {
            Err(reason) => self.event(Event::LocalSkipped { reason }),
            Ok(hash) => self.create_item(clip, hash, t),
        }
        self.take()
    }

    /// The user no longer wants the latest own items (of any kind, and sent by hand) to go out
    /// ("Sync" or "sync passwords" turned off): drop their data, as [`Engine::tick`] does when
    /// they expire, so that they are neither offered, retried nor served. With
    /// `only_sensitive`, normal items stay. An
    /// offer or a transfer that was already returned is not taken back.
    pub fn forget_own(&mut self, only_sensitive: bool) -> Vec<Output> {
        self.own.forget(|o| o.sensitive() || !only_sensitive);
        self.take()
    }

    fn admit_local(&self, clip: &LocalClip) -> Result<ContentHash, LocalSkip> {
        if clip.data.is_empty() {
            return Err(LocalSkip::Empty);
        }
        if clip.own_write {
            return Err(LocalSkip::OwnWrite);
        }
        let data = clip.data.as_bytes();
        let (mime, max) = match clip.image {
            None if std::str::from_utf8(data).is_err() => return Err(LocalSkip::NotText),
            None => (TEXT_MIME, self.cfg.max_send_bytes),
            Some(_) if self.cfg.max_image_bytes == 0 => return Err(LocalSkip::ImagesOff),
            Some(f) if !f.matches(data) => return Err(LocalSkip::NotImage),
            Some(f) => (f.mime(), self.cfg.max_image_bytes),
        };
        let hash = self.hasher.content_hash(mime, data);
        // Without a watch the caller leaves out our own writes.
        if self.cfg.watches_clipboard
            && (self.last_applied.is_some_and(|(h, _)| h == hash)
                || self.last_written == Some(hash))
        {
            return Err(LocalSkip::Echo);
        }
        if clip.image.is_none() && contains_pairing_uri(data) {
            return Err(LocalSkip::PairingUri);
        }
        if clip.sensitivity != Sensitivity::Normal
            && !self.peers.values().any(|p| p.policy.send_sensitive)
        {
            return Err(LocalSkip::Sensitive);
        }
        let size = clip.data.len() as u64;
        if size > max {
            return Err(LocalSkip::TooLarge { size });
        }
        Ok(hash)
    }

    fn create_item(&mut self, clip: LocalClip, hash: ContentHash, t: Time) {
        let counter = self.next_counter;
        if counter == u64::MAX {
            self.event(Event::LocalSkipped {
                reason: LocalSkip::CounterExhausted,
            });
            return;
        }
        let hlc = self.clock.now(t.wall_ms);
        if counter > self.counter_reserved {
            self.counter_reserved = counter.saturating_add(COUNTER_RESERVE_BLOCK - 1);
            self.out.push(Output::Persist(self.persistent_state()));
        }
        self.next_counter = counter + 1;
        let id = ClipItemId {
            origin: self.cfg.local,
            counter,
        };
        let sensitive = clip.sensitivity != Sensitivity::Normal;
        let size = clip.data.len() as u64;
        let own = OwnItem {
            id,
            hlc,
            hash,
            size,
            image: clip.image,
            data: Some(clip.data),
            sensitivity: clip.sensitivity,
            ttl_seconds: if sensitive {
                self.cfg.sensitive_ttl_seconds
            } else {
                0
            },
            source: clip.source,
            created_mono: t.mono_ms,
        };
        self.current = Some(CurrentItem {
            id,
            stamp: Stamp {
                hlc,
                origin: self.cfg.local,
            },
            hash,
        });
        let offered = self
            .peers
            .values()
            .filter(|p| {
                p.session
                    .as_ref()
                    .is_some_and(|s| refusal(&own, p.policy, s).is_none())
            })
            .count();
        let explicit = own.explicit();
        if explicit {
            self.own.explicit = Some(own.clone());
        }
        self.own.latest = Some(own);
        self.event(Event::LocalItemCreated {
            id,
            offered: u32::try_from(offered).unwrap_or(u32::MAX),
        });
        let peers: Vec<DeviceId> = self.peers.keys().copied().collect();
        for peer in peers {
            let p = self.peers.get_mut(&peer).expect("listed");
            if p.policy.send == SendMode::Manual && !explicit {
                // Not for this peer: what it waits for stays as it is.
                if p.session.is_some() && !std::mem::replace(&mut p.by_hand_told, true) {
                    let reason = NotOffered::ByHand;
                    self.event(Event::NotOffered { peer, id, reason });
                }
                continue;
            }
            p.settled = counter - 1;
            if let Some(s) = p.session.as_mut() {
                s.offer_pending = None;
                s.offer_refused = false;
                s.retries = 0;
                s.serves = (None, 0);
                self.try_offer(peer, t);
            }
        }
    }

    /// Offer the latest own item of `peer` now ([`Peer::latest`]), unless it is settled, or mark
    /// it pending if the peer's offer rate is used up. Only [`OwnItem`]s can be offered.
    fn try_offer(&mut self, peer: DeviceId, t: Time) {
        let Some(p) = self.peers.get_mut(&peer) else {
            return;
        };
        let own = p.latest(&self.own);
        let Some(s) = p.session.as_mut() else {
            return;
        };
        // Whatever happens now settles it: a refusal is reported once, not on every tick.
        let waited = s.offer_pending.take().is_some();
        // None, or one that is settled: the mode was changed while another item waited.
        let Some(own) = own.filter(|o| o.id.counter > p.settled) else {
            return;
        };
        // Defence in depth: `OwnItem` is only built with the local origin, so this never fires.
        if own.id.origin != self.cfg.local {
            debug_assert!(false, "only own items are offered");
            return;
        }
        let Some(data) = own.data.as_ref() else {
            return; // expired (05 §5.6): nothing to offer or serve
        };
        if let Some(reason) = refusal(own, p.policy, s) {
            s.offer_refused = waited;
            let id = own.id;
            self.event(Event::NotOffered { peer, id, reason });
            return;
        }
        if !s.send_bucket.try_take(t.mono_ms) {
            s.offer_pending = Some(t.mono_ms);
            return;
        }
        // Images are always pulled.
        let inline =
            own.image.is_none() && data.len() as u64 <= u64::from(s.limits.max_inline_bytes);
        let offer = own.offer(inline);
        if !s.offered.contains(&own.id) {
            if s.offered.len() == OFFERED_MEMORY {
                s.offered.pop_front();
            }
            s.offered.push_back(own.id);
        }
        // It replaces older ones, also if the mode changes to one that selects them.
        p.settled = p.settled.max(own.id.counter - 1);
        self.out.push(Output::SendOffer { peer, offer });
    }

    fn ack(&mut self, peer: DeviceId, id: Option<nibble_proto::v1::ClipItemId>, status: AckStatus) {
        self.out.push(Output::SendAck {
            peer,
            ack: ClipAck {
                id,
                status: status as i32,
            },
        });
    }

    /// A `ClipOffer` from `peer` (its TLS-authenticated device ID): 05 §5.5.
    pub fn on_offer(&mut self, peer: DeviceId, offer: &ClipOffer, t: Time) -> Vec<Output> {
        let Some(p) = self.peers.get_mut(&peer) else {
            return self.take();
        };
        let Some(s) = p.session.as_mut() else {
            return self.take();
        };
        if !(s.caps.clip_text() || s.caps.clip_image()) {
            self.out.push(Output::SendError {
                peer,
                code: ErrorCode::NotNegotiated,
            });
            return self.take();
        }
        let rate_ok = s.recv_bucket.try_take(t.mono_ms);
        // An item that will only be held says nothing about the clipboard: it is compared with
        // the one that waits.
        let asks = p.policy.recv == RecvMode::Ask;
        let waiting = p.held.as_ref().map(HeldItem::as_current);
        let view = ReceiverView {
            local: self.cfg.local,
            sender: peer,
            wall_ms: t.wall_ms,
            current: if asks {
                waiting.as_ref()
            } else {
                self.current.as_ref()
            },
            seen: &self.seen,
            rate_ok,
            recv_allowed: s.caps.recv && p.policy.recv.is_on(),
            image_recv_allowed: s.caps.image.recv && p.policy.recv.is_on(),
            max_image_bytes: self.cfg.max_image_bytes,
            accept_sensitive: p.policy.recv_sensitive,
            limits: self.cfg.receive_limits,
        };
        let id = ClipItemId::from_wire(offer.id.as_ref()).ok();
        let check = check_offer(&view, offer, &self.hasher);
        if let OfferCheck::SameContent(c) | OfferCheck::NeedData(c) = &check {
            // A newer item of this peer: its running image pull is not wanted any more.
            self.cancel_image_pull(peer, Some(c.stamp), Reason::PullFailed);
        }
        match check {
            OfferCheck::BadRequest(e) => {
                self.out.push(Output::SendError {
                    peer,
                    code: ErrorCode::BadRequest,
                });
                self.event(Event::OfferDecided {
                    peer,
                    id: None,
                    status: AckStatus::Unspecified,
                    reason: Reason::Malformed(e),
                });
            }
            OfferCheck::Final(v) => {
                if let Reason::ClockAhead { skew_ms } = v.reason {
                    self.event(Event::PeerClockAhead {
                        peer,
                        skew_secs: skew_ms.saturating_add(500) / 1000,
                    });
                }
                self.finish(peer, offer.id.clone(), id, v.status, v.reason);
            }
            OfferCheck::SameContent(c) if self.cfg.watches_clipboard && !asks => {
                self.current = Some(CurrentItem {
                    id: c.id,
                    stamp: c.stamp,
                    hash: c.hash,
                });
                self.clock.observe(c.stamp.hlc, t.wall_ms);
                self.finish(
                    peer,
                    offer.id.clone(),
                    id,
                    AckStatus::Duplicate,
                    Reason::SameContent,
                );
            }
            OfferCheck::SameContent(c) | OfferCheck::NeedData(c) => match c.inline.clone() {
                Some(data) => self.complete(peer, c, data, t),
                None => self.start_pull(peer, c),
            },
        }
        self.take()
    }

    /// Send the final ack and update the seen-set.
    fn finish(
        &mut self,
        peer: DeviceId,
        wire_id: Option<nibble_proto::v1::ClipItemId>,
        id: Option<ClipItemId>,
        status: AckStatus,
        reason: Reason,
    ) {
        if let Some(id) = id
            && adds_to_seen(status)
        {
            self.seen.insert(id);
        }
        self.ack(peer, wire_id, status);
        self.event(Event::OfferDecided {
            peer,
            id,
            status,
            reason,
        });
    }

    /// Makes room for one more image pull: ends the oldest one if `c` is newer. False: `c`
    /// gets no slot.
    fn image_slot(&mut self, peer: DeviceId, c: &Candidate) -> bool {
        let others: Vec<(Stamp, DeviceId)> = self
            .peers
            .iter()
            .filter(|(id, _)| **id != peer)
            .filter_map(|(id, p)| {
                let pull = p.session.as_ref()?.pull.as_ref()?;
                pull.candidate.image?;
                Some((pull.candidate.stamp, *id))
            })
            .collect();
        if others.len() < MAX_IMAGE_PULLS {
            return true;
        }
        let (oldest, from) = others.into_iter().min().expect("not empty");
        if oldest >= c.stamp {
            return false;
        }
        self.cancel_image_pull(from, None, Reason::PullFailed);
        true
    }

    fn start_pull(&mut self, peer: DeviceId, c: Candidate) {
        if c.image.is_some() && !self.image_slot(peer, &c) {
            let id = c.id;
            self.finish(
                peer,
                Some(id.to_wire()),
                Some(id),
                AckStatus::Unavailable,
                Reason::PullFailed,
            );
            return;
        }
        let s = self
            .peers
            .get_mut(&peer)
            .and_then(|p| p.session.as_mut())
            .expect("session checked by caller");
        if !s.caps.pull {
            let id = c.id;
            self.finish(
                peer,
                Some(id.to_wire()),
                Some(id),
                AckStatus::Unavailable,
                Reason::PullFailed,
            );
            return;
        }
        let transfer_id = s.next_transfer_id;
        s.next_transfer_id += 1;
        let old = s.pull.replace(PendingPull {
            transfer_id,
            candidate: c.clone(),
        });
        // One origin's items are ordered (one HLC), so a newer offer from the same peer
        // supersedes the one being pulled.
        if let Some(old) = old {
            self.out.push(Output::CancelPull {
                peer,
                transfer_id: old.transfer_id,
            });
            let id = old.candidate.id;
            self.finish(
                peer,
                Some(id.to_wire()),
                Some(id),
                AckStatus::Unavailable,
                Reason::PullFailed,
            );
        }
        self.out.push(Output::SendRequest {
            peer,
            request: ClipRequest {
                id: Some(c.id.to_wire()),
                mime: c.mime,
                transfer_id,
                offset: 0,
            },
        });
    }

    /// The outcome of a pull started by [`Output::SendRequest`]: the received bytes, or `None`
    /// if it failed (`Error{NOT_AVAILABLE}`, reset, stall, size violation).
    pub fn on_pull_result(
        &mut self,
        peer: DeviceId,
        transfer_id: u64,
        data: Option<Vec<u8>>,
        t: Time,
    ) -> Vec<Output> {
        let pending = self
            .peers
            .get_mut(&peer)
            .and_then(|p| p.session.as_mut())
            .and_then(|s| {
                if s.pull
                    .as_ref()
                    .is_some_and(|x| x.transfer_id == transfer_id)
                {
                    s.pull.take()
                } else {
                    None
                }
            });
        if let Some(PendingPull { candidate, .. }) = pending {
            match data {
                Some(data) => match self.refused_now(peer, &candidate) {
                    None => self.complete(peer, candidate, ClipData::new(data), t),
                    Some(reason) => {
                        let id = candidate.id;
                        let status = AckStatus::RejectedPolicy;
                        self.finish(peer, Some(id.to_wire()), Some(id), status, reason);
                    }
                },
                None => {
                    let id = candidate.id;
                    self.finish(
                        peer,
                        Some(id.to_wire()),
                        Some(id),
                        AckStatus::Unavailable,
                        Reason::PullFailed,
                    );
                }
            }
        }
        self.take()
    }

    /// Checks 6 and 7 again for a pulled item: the grants may have changed during the pull.
    fn refused_now(&self, peer: DeviceId, c: &Candidate) -> Option<Reason> {
        let p = self.peers.get(&peer)?;
        let allowed = |s: &Session| match c.image {
            None => s.caps.recv,
            Some(_) => s.caps.image.recv && self.cfg.max_image_bytes > 0,
        };
        if !(p.policy.recv.is_on() && p.session.as_ref().is_some_and(allowed)) {
            Some(Reason::ReceiveDisabled)
        } else if c.sensitive && !p.policy.recv_sensitive {
            Some(Reason::SensitiveNotAccepted)
        } else {
            None
        }
    }

    /// Checks 12–14 and the apply step: write the item, or hold it if the user is asked *now*
    /// (the mode may have changed during a pull).
    fn complete(&mut self, peer: DeviceId, c: Candidate, data: ClipData, t: Time) {
        let Some(p) = self.peers.get_mut(&peer) else {
            return;
        };
        let asks = p.policy.recv == RecvMode::Ask;
        let waiting = p.held.as_ref().map(HeldItem::as_current);
        let current = if asks {
            waiting.as_ref()
        } else {
            self.current.as_ref()
        };
        let mut v = check_data(&c, data.as_bytes(), current, &self.hasher);
        // An ID stands for one content: whoever shows an item takes it by its ID. The seen-set
        // does not hold that up alone, since a pull may still run and a flood empties it.
        if asks && v.status == AckStatus::Applied && c.id.counter <= p.held_max {
            v.status = AckStatus::Duplicate;
            v.reason = Reason::AlreadySeen;
        }
        if v.status == AckStatus::Applied {
            self.clock.observe(c.stamp.hlc, t.wall_ms);
            let ttl = effective_ttl(c.sensitive, c.ttl_seconds, self.cfg.sensitive_ttl_seconds);
            if asks {
                v.reason = Reason::Held;
                let drop_at = t.mono_ms.saturating_add(u64::from(ttl) * 1000);
                p.held_max = c.id.counter;
                p.held = Some(HeldItem {
                    id: c.id,
                    image: c.image,
                    data,
                    sensitive: c.sensitive,
                    arrived_ms: t.wall_ms,
                    stamp: c.stamp,
                    hash: c.hash,
                    ttl_seconds: ttl,
                    drop_at: c.sensitive.then_some(drop_at),
                });
                self.out.push(Output::HeldChanged);
            } else {
                let item = ReceivedItem {
                    id: c.id,
                    mime: c.mime.clone(),
                    data,
                    sensitive: c.sensitive,
                    ttl_seconds: ttl,
                };
                self.write(item, c.stamp, c.hash, t);
            }
        }
        self.finish(peer, Some(c.id.to_wire()), Some(c.id), v.status, v.reason);
    }

    /// Write a received item, which becomes the current one.
    fn write(&mut self, item: ReceivedItem, stamp: Stamp, hash: ContentHash, t: Time) {
        let id = item.id;
        self.current = Some(CurrentItem { id, stamp, hash });
        self.last_applied = Some((hash, id));
        self.last_written = Some(hash);
        let ttl = u64::from(item.ttl_seconds) * 1000;
        self.ttl_clear = (ttl > 0).then(|| (id, hash, t.mono_ms.saturating_add(ttl)));
        self.out.push(Output::WriteClipboard(item));
    }

    /// A `ClipAck` from `peer` (04 §4.4).
    pub fn on_ack(&mut self, peer: DeviceId, ack: &ClipAck, t: Time) -> Vec<Output> {
        let status = AckStatus::try_from(ack.status).unwrap_or(AckStatus::Unspecified);
        let id = ClipItemId::from_wire(ack.id.as_ref()).ok();
        let offered = self
            .peers
            .get(&peer)
            .and_then(|p| p.session.as_ref())
            .zip(id)
            .is_some_and(|(s, id)| s.offered.contains(&id));
        let (Some(id), true, false) = (id, offered, status == AckStatus::Unspecified) else {
            self.event(Event::AckIgnored { peer });
            return self.take();
        };
        self.event(Event::AckReceived { peer, id, status });
        let p = self.peers.get_mut(&peer).expect("checked");
        if p.latest(&self.own).is_some_and(|o| o.id == id) {
            match status {
                // Its pull failed: of many quick copies, the last one's request can be one too
                // many. Nothing else would bring the item to the peer.
                AckStatus::Unavailable => {
                    if let Some(s) = p.session.as_mut()
                        && s.retries < UNAVAILABLE_RETRIES
                    {
                        s.retries += 1;
                        s.offer_pending = Some(t.mono_ms.saturating_add(UNAVAILABLE_RETRY_MS));
                    }
                }
                AckStatus::RateLimited => {
                    if let Some(s) = p.session.as_mut() {
                        s.offer_pending = Some(t.mono_ms.saturating_add(RATE_LIMITED_RETRY_MS));
                    }
                }
                _ => p.settled = id.counter,
            }
        }
        self.take()
    }

    /// A `ClipRequest` from `peer` (04 §4.4, 05 §5.6). The outstanding-request limit (4 per
    /// peer) is enforced by the transport, which knows when payload streams end.
    pub fn on_request(&mut self, peer: DeviceId, req: &ClipRequest, t: Time) -> Vec<Output> {
        let Some(p) = self.peers.get_mut(&peer) else {
            return self.take();
        };
        let policy = p.policy;
        let latest = p.latest(&self.own);
        let Some(s) = p.session.as_mut() else {
            return self.take();
        };
        let err = |code| Output::SendError { peer, code };
        if !((s.caps.clip_text() || s.caps.clip_image()) && s.caps.pull) {
            self.out.push(err(ErrorCode::NotNegotiated));
            return self.take();
        }
        if validate::clip_request(req).is_err() || req.transfer_id <= s.peer_last_transfer_id {
            self.out.push(err(ErrorCode::BadRequest));
            return self.take();
        }
        s.peer_last_transfer_id = req.transfer_id;
        let id = ClipItemId::from_wire(req.id.as_ref()).ok();
        let serve = latest.filter(|o| {
            Some(o.id) == id
                && s.offered.contains(&o.id)
                && req.mime == o.mime()
                && o.age(t) <= LATEST_ITEM_MAX_AGE_MS
                && o.data.is_some()
                && may_send(o, policy, s.caps).is_ok()
        });
        let Some(own) = serve else {
            self.out.push(err(ErrorCode::NotAvailable));
            return self.take();
        };
        if s.serves.0 != Some(own.id) {
            s.serves = (Some(own.id), 0);
        }
        if s.serves.1 >= MAX_SERVES_PER_SESSION {
            self.out.push(err(ErrorCode::NotAvailable));
            return self.take();
        }
        s.serves.1 += 1;
        let out = Output::ServePull {
            peer,
            transfer_id: req.transfer_id,
            id: own.id,
            data: own.data.clone().expect("filtered"),
        };
        self.out.push(out);
        self.take()
    }

    /// Time passed: TTL clears and held sensitive items (05 §5.8), expiry of the own items' data
    /// (05 §5.6) and
    /// offers waiting for the peer's offer rate. Call it at least every few hundred ms while
    /// anything is pending; it is cheap.
    pub fn tick(&mut self, t: Time) -> Vec<Output> {
        if let Some((id, hash, at)) = self.ttl_clear
            && t.mono_ms >= at
        {
            self.ttl_clear = None;
            // Without a watch, `current` says nothing about the clipboard: the platform
            // compares what it holds.
            if !self.cfg.watches_clipboard || self.current.is_some_and(|c| c.id == id) {
                self.out.push(Output::ClearClipboard { id, hash });
            }
        }
        self.own.forget(|o| o.age(t) > LATEST_ITEM_MAX_AGE_MS);
        self.expire_held(t);
        let due: Vec<DeviceId> = self
            .peers
            .iter_mut()
            .filter_map(|(id, p)| {
                let s = p.session.as_mut()?;
                let ready = s.offer_pending.is_some_and(|at| t.mono_ms >= at)
                    && s.send_bucket.ready(t.mono_ms);
                ready.then_some(*id)
            })
            .collect();
        for peer in due {
            self.try_offer(peer, t);
        }
        self.take()
    }
}
