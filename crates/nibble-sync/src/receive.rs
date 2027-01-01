// SPDX-License-Identifier: GPL-3.0-or-later
//! The receive-side decision of docs/protocol/05 §5.5, as pure functions.
//!
//! [`check_offer`] runs checks 1–10 in table order and stops at the first that applies.
//! If the offer survives, the caller gets the data (inline, or by pull: check 11) and runs
//! [`check_data`] for checks 12–14. The [`Engine`](crate::Engine) wires these to its state;
//! the `offer-decision` test vectors (10 §10.3) exercise them directly.

use nibble_proto::v1::{AckStatus, ClipOffer, ClipRep, ClipSource};
use nibble_proto::validate::{self, EffectiveLimits, OfferError};

use crate::hlc::Hlc;
use crate::id::{ClipItemId, DeviceId};
use crate::image::ImageFormat;
use crate::lww::Stamp;
use crate::policy::{TEXT_MIME, is_canonical_mime, is_sensitive};
use crate::seen::SeenSet;
use crate::{ContentHash, ContentHasher};

/// The item a device believes is in its clipboard (05 §5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurrentItem {
    /// Its id.
    pub id: ClipItemId,
    /// Its `(hlc, origin)`.
    pub stamp: Stamp,
    /// Its content hash.
    pub hash: ContentHash,
}

/// Everything the receiver knows when an offer arrives.
#[derive(Debug, Clone, Copy)]
pub struct ReceiverView<'a> {
    /// The receiver's own device ID.
    pub local: DeviceId,
    /// The sending peer's device ID, derived from its TLS-authenticated key.
    pub sender: DeviceId,
    /// The receiver's wall clock, Unix ms (check 5).
    pub wall_ms: u64,
    /// The receiver's current item; if it asks, the item of this peer that waits.
    pub current: Option<&'a CurrentItem>,
    /// The receiver's seen-set.
    pub seen: &'a SeenSet,
    /// Check 1: the peer's token bucket had a token for this offer.
    pub rate_ok: bool,
    /// Check 6: receiving text from this peer is granted and the effective direction allows it.
    pub recv_allowed: bool,
    /// Check 6 for an image (`clip.image`).
    pub image_recv_allowed: bool,
    /// Check 8 for an image: the largest one we take (0: none).
    pub max_image_bytes: u64,
    /// Check 7: the user opted in to receiving sensitive items from this peer.
    pub accept_sensitive: bool,
    /// The receiver's own receive limits (what it advertised): checks 2 and 8.
    pub limits: EffectiveLimits,
}

/// Why an offer got its ack. Diagnostics only: carries IDs, sizes and times, never content or
/// hashes (07 §7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Check 1.
    RateLimited,
    /// Check 2: 04 §4.4 structural rules (from `nibble_proto::validate`).
    Malformed(OfferError),
    /// Check 2: a rep's MIME is not in canonical form (05 §5.2).
    NonCanonicalMime,
    /// Check 2: `inline_data` larger than the receiver's `max_inline_bytes`.
    InlineTooLarge,
    /// Check 2: the selected rep's inline data does not match its hash.
    InlineHashMismatch,
    /// Check 2: an image with inline data (images are always pulled).
    InlineImage,
    /// Check 2: neither a text rep nor an image rep we know (04 §4.4).
    NoUsableRep,
    /// Check 3: `id.origin` is a third device, not the sender (forwarding attempt).
    ForeignOrigin,
    /// Check 3: `id.origin` is the receiver itself (an item reflected back to its origin).
    Reflected,
    /// Check 4.
    AlreadySeen,
    /// Check 5: `hlc.ms` is this many ms ahead of the receiver's wall clock.
    ClockAhead {
        /// Skew in milliseconds (> the drift bound).
        skew_ms: u64,
    },
    /// Check 6.
    ReceiveDisabled,
    /// Check 7.
    SensitiveNotAccepted,
    /// Check 8: the selected rep's size.
    TooLarge {
        /// Announced size.
        size: u64,
    },
    /// Check 9.
    Stale,
    /// Check 10: same content as the current item.
    SameContent,
    /// Check 11.
    PullFailed,
    /// Check 12: hash mismatch.
    HashMismatch,
    /// Check 12: not UTF-8.
    InvalidUtf8,
    /// Check 12: the data does not start like its image format.
    BadSignature,
    /// Check 13.
    StaleAfterData,
    /// Check 14.
    Applied,
    /// Check 14 for a receiver that asks: kept until the user decides.
    Held,
}

impl Reason {
    /// The row of the 05 §5.5 table that decided (1–14).
    pub fn check(&self) -> u8 {
        match self {
            Reason::RateLimited => 1,
            Reason::Malformed(_)
            | Reason::NonCanonicalMime
            | Reason::InlineTooLarge
            | Reason::InlineHashMismatch
            | Reason::InlineImage
            | Reason::NoUsableRep => 2,
            Reason::ForeignOrigin | Reason::Reflected => 3,
            Reason::AlreadySeen => 4,
            Reason::ClockAhead { .. } => 5,
            Reason::ReceiveDisabled => 6,
            Reason::SensitiveNotAccepted => 7,
            Reason::TooLarge { .. } => 8,
            Reason::Stale => 9,
            Reason::SameContent => 10,
            Reason::PullFailed => 11,
            Reason::HashMismatch | Reason::InvalidUtf8 | Reason::BadSignature => 12,
            Reason::StaleAfterData => 13,
            Reason::Applied | Reason::Held => 14,
        }
    }
}

/// A final ack status with its reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// The `ClipAck.status` to send.
    pub status: AckStatus,
    /// Why (diagnostics).
    pub reason: Reason,
}

impl Verdict {
    fn new(status: AckStatus, reason: Reason) -> Self {
        Self { status, reason }
    }
}

/// True if an item whose final ack is `status` is added to the seen-set (05 §5.5).
pub fn adds_to_seen(status: AckStatus) -> bool {
    matches!(
        status,
        AckStatus::Applied
            | AckStatus::Duplicate
            | AckStatus::Stale
            | AckStatus::RejectedPolicy
            | AckStatus::TooLarge
    )
}

/// An offer that passed checks 1–9, reduced to what the receiver uses (the selected rep).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Item id (origin = the sender).
    pub id: ClipItemId,
    /// `(hlc, origin)`.
    pub stamp: Stamp,
    /// The selected rep's hash.
    pub hash: ContentHash,
    /// The selected rep's MIME ([`TEXT_MIME`] or an image's).
    pub mime: String,
    /// The format, if the item is an image.
    pub image: Option<ImageFormat>,
    /// The selected rep's size.
    pub size: u64,
    /// `sensitivity` ≠ `NORMAL` (unknown values count as sensitive).
    pub sensitive: bool,
    /// `ttl_seconds` as received, clamped to 86400.
    pub ttl_seconds: u32,
    /// `source`, unknown values mapped to `UNSPECIFIED`.
    pub source: ClipSource,
    /// The inline data, already checked against the hash; `None` means pull (check 11).
    pub inline: Option<crate::ClipData>,
}

/// Result of checks 1–10.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferCheck {
    /// A final ack (checks 1–9). Reply `ClipAck{offer.id, status}`.
    Final(Verdict),
    /// Check 2 failed and the id is not valid: reply `Error{BAD_REQUEST}`, no ack (04 §4.4).
    BadRequest(OfferError),
    /// Check 10: same content as the current item. Final ack `DUPLICATE`; the offer becomes the
    /// current item (metadata only) and the receiver runs `observe(hlc)`.
    SameContent(Candidate),
    /// Checks 1–10 passed: get the data (check 11), then run [`check_data`].
    NeedData(Candidate),
}

/// The selected rep: the one with [`TEXT_MIME`], else the first image (04 §4.4, SR1-31).
fn selected_rep(offer: &ClipOffer) -> Option<&ClipRep> {
    offer.reps.iter().find(|r| r.mime == TEXT_MIME).or_else(|| {
        offer
            .reps
            .iter()
            .find(|r| ImageFormat::from_mime(&r.mime).is_some())
    })
}

fn check_structure<H: ContentHasher>(
    view: &ReceiverView<'_>,
    offer: &ClipOffer,
    hasher: &H,
) -> Result<(), Result<Verdict, OfferError>> {
    let invalid = |reason| Err(Ok(Verdict::new(AckStatus::Invalid, reason)));
    if let Err(e) = validate::clip_offer(offer) {
        return if e.has_valid_id() {
            invalid(Reason::Malformed(e))
        } else {
            Err(Err(e))
        };
    }
    if !offer.reps.iter().all(|r| is_canonical_mime(&r.mime)) {
        return invalid(Reason::NonCanonicalMime);
    }
    let max_inline = u64::from(view.limits.max_inline_bytes);
    if offer
        .reps
        .iter()
        .any(|r| r.size > max_inline && r.inline_data.is_some())
    {
        return invalid(Reason::InlineTooLarge);
    }
    let Some(rep) = selected_rep(offer) else {
        return Err(Ok(Verdict::new(
            AckStatus::RejectedPolicy,
            Reason::NoUsableRep,
        )));
    };
    if rep.mime != TEXT_MIME && rep.inline_data.is_some() {
        return invalid(Reason::InlineImage);
    }
    if let Some(data) = &rep.inline_data
        && hasher.content_hash(&rep.mime, data).0[..] != rep.hash[..]
    {
        return invalid(Reason::InlineHashMismatch);
    }
    Ok(())
}

/// Checks 1–10 of 05 §5.5, in order.
pub fn check_offer<H: ContentHasher>(
    view: &ReceiverView<'_>,
    offer: &ClipOffer,
    hasher: &H,
) -> OfferCheck {
    let fin = |status, reason| OfferCheck::Final(Verdict::new(status, reason));
    // 1. Rate.
    if !view.rate_ok {
        return fin(AckStatus::RateLimited, Reason::RateLimited);
    }
    // 2. Structure (04 §4.4).
    match check_structure(view, offer, hasher) {
        Ok(()) => {}
        Err(Ok(v)) => return OfferCheck::Final(v),
        Err(Err(e)) => return OfferCheck::BadRequest(e),
    }
    let Ok(id) = crate::id::ClipItemId::from_wire(offer.id.as_ref()) else {
        unreachable!("validated by check 2");
    };
    let rep = selected_rep(offer).expect("checked in check 2");
    // 3. Origin must be the authenticated sender: no forwarding, no reflection.
    if id.origin != view.sender || view.sender == view.local {
        let reason = if id.origin == view.local {
            Reason::Reflected
        } else {
            Reason::ForeignOrigin
        };
        return fin(AckStatus::RejectedPolicy, reason);
    }
    // 4. Seen.
    if view.seen.contains(&id) {
        return fin(AckStatus::Duplicate, Reason::AlreadySeen);
    }
    // 5. Drift bound.
    let hlc = Hlc(offer.hlc);
    if let Some(skew_ms) = hlc.ahead_of(view.wall_ms) {
        return fin(AckStatus::Invalid, Reason::ClockAhead { skew_ms });
    }
    // 6. Direction / grant.
    let image = ImageFormat::from_mime(&rep.mime);
    let allowed = match image {
        None => view.recv_allowed,
        Some(_) => view.image_recv_allowed,
    };
    if !allowed {
        return fin(AckStatus::RejectedPolicy, Reason::ReceiveDisabled);
    }
    // 7. Sensitive.
    let sensitive = is_sensitive(offer.sensitivity);
    if sensitive && !view.accept_sensitive {
        return fin(AckStatus::RejectedPolicy, Reason::SensitiveNotAccepted);
    }
    // 8. Size.
    let max = match image {
        None => view.limits.max_clip_bytes,
        Some(_) => view.max_image_bytes,
    };
    if rep.size > max {
        return fin(AckStatus::TooLarge, Reason::TooLarge { size: rep.size });
    }
    // 9. LWW.
    let stamp = Stamp {
        hlc,
        origin: id.origin,
    };
    if view.current.is_some_and(|c| stamp <= c.stamp) {
        return fin(AckStatus::Stale, Reason::Stale);
    }
    let hash = ContentHash::from_slice(&rep.hash).expect("checked in check 2");
    let candidate = Candidate {
        id,
        stamp,
        hash,
        mime: rep.mime.clone(),
        image,
        size: rep.size,
        sensitive,
        ttl_seconds: validate::ttl_seconds(offer.ttl_seconds),
        source: validate::clip_source(offer.source),
        inline: rep.inline_data.as_deref().map(crate::ClipData::new),
    };
    // 10. Same content as the current item. v1.0 compares the selected rep's hash, which is
    // `content_hash` for every v1.0 sender (one rep).
    if view.current.is_some_and(|c| c.hash == hash) {
        return OfferCheck::SameContent(candidate);
    }
    OfferCheck::NeedData(candidate)
}

/// Checks 12–14 once the data is there (inline, or pulled at check 11). `current` is as in
/// [`ReceiverView::current`], but *now* (it may have changed during a pull).
pub fn check_data<H: ContentHasher>(
    candidate: &Candidate,
    data: &[u8],
    current: Option<&CurrentItem>,
    hasher: &H,
) -> Verdict {
    // 12. Hash and UTF-8 (05 §5.2).
    if u64::try_from(data.len()).ok() != Some(candidate.size)
        || hasher.content_hash(&candidate.mime, data) != candidate.hash
    {
        return Verdict::new(AckStatus::Invalid, Reason::HashMismatch);
    }
    if candidate.mime == TEXT_MIME && std::str::from_utf8(data).is_err() {
        return Verdict::new(AckStatus::Invalid, Reason::InvalidUtf8);
    }
    if candidate.image.is_some_and(|f| !f.matches(data)) {
        return Verdict::new(AckStatus::Invalid, Reason::BadSignature);
    }
    // 13. Re-check 9.
    if current.is_some_and(|c| candidate.stamp <= c.stamp) {
        return Verdict::new(AckStatus::Stale, Reason::StaleAfterData);
    }
    // 14. Apply.
    Verdict::new(AckStatus::Applied, Reason::Applied)
}
