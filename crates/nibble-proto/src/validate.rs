// SPDX-License-Identifier: GPL-3.0-or-later
//! Structural value checks of docs/protocol/04 and 02 §2.4 whose failure is **not** fatal for
//! the stream. Each function says which reply the spec gives; the caller sends it.
//!
//! Only rules that need nothing but the message itself are here. Rules that need session or
//! sync state (sender's device ID, receiver limits, outstanding requests, content hash
//! verification, MIME canonicalisation beyond the character set) belong to `nibble-sync`,
//! `nibble-crypto` and `nibble-transport`.

use std::collections::BTreeSet;

use crate::limits::{
    CONTENT_HASH_BYTES, DEVICE_ID_BYTES, DISC_KEY_BYTES, FILE_OFFER_ID_BYTES, MAX_FILE_NAME_BYTES,
    MAX_FILE_SIZE, MAX_FS_DEPTH, MAX_MIME_BYTES, MAX_NAME_BYTES, MAX_OFFER_FILES, MAX_REPS,
    MAX_TTL_SECONDS, PAIRING_MAC_BYTES, PAIRING_SHARE_BYTES, PAIRING_VERSION, PAIRING_VERSION_CODE,
    receive,
};
use crate::v1::{
    ClipItemId, ClipOffer, ClipRep, ClipRequest, ClipSource, DiscoveryKeyUpdate, FileOffer,
    FsEntry, FsEntryKind, FsRequest, Limits, PairAccept, PairComplete, PairConfirm,
    PairRejectReason, PairRequest, PairShare, Sensitivity, StreamHeader, StreamKind,
};

/// A `ClipItemId` is malformed (04 §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ItemIdError {
    /// The id is absent.
    #[error("item id missing")]
    Missing,
    /// `origin` is not [`DEVICE_ID_BYTES`] long.
    #[error("origin is {0} bytes, expected {DEVICE_ID_BYTES}")]
    OriginLength(usize),
    /// `counter` is 0.
    #[error("counter is 0")]
    ZeroCounter,
}

/// Check an optional `ClipItemId` field.
pub fn clip_item_id(id: Option<&ClipItemId>) -> Result<&ClipItemId, ItemIdError> {
    let id = id.ok_or(ItemIdError::Missing)?;
    if id.origin.len() != DEVICE_ID_BYTES {
        return Err(ItemIdError::OriginLength(id.origin.len()));
    }
    if id.counter == 0 {
        return Err(ItemIdError::ZeroCounter);
    }
    Ok(id)
}

/// A `ClipRep` is malformed (04 §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RepError {
    /// `mime` is empty, longer than [`MAX_MIME_BYTES`], or not printable ASCII without spaces.
    #[error("mime is not a canonical MIME string of at most {MAX_MIME_BYTES} bytes")]
    Mime,
    /// `size` is 0.
    #[error("size is 0")]
    ZeroSize,
    /// `hash` is not [`CONTENT_HASH_BYTES`] long.
    #[error("hash is {0} bytes, expected {CONTENT_HASH_BYTES}")]
    HashLength(usize),
    /// `inline_data` is present and its length differs from `size`.
    #[error("inline data length differs from size")]
    InlineLength,
}

/// A `ClipOffer` is malformed (04 §4.4).
///
/// Reply: `ClipAck{INVALID}` if [`has_valid_id`](Self::has_valid_id), else
/// `Error{BAD_REQUEST}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OfferError {
    /// The item id is missing or malformed.
    #[error("offer id: {0}")]
    Id(ItemIdError),
    /// `hlc` is 0.
    #[error("hlc is 0")]
    ZeroHlc,
    /// `content_hash` is not [`CONTENT_HASH_BYTES`] long.
    #[error("content hash is {0} bytes, expected {CONTENT_HASH_BYTES}")]
    ContentHashLength(usize),
    /// `reps` is empty or has more than [`MAX_REPS`] entries.
    #[error("{0} representations, expected 1 to {MAX_REPS}")]
    RepCount(usize),
    /// Two reps have the same `mime`.
    #[error("rep {index}: duplicate mime")]
    DuplicateMime {
        /// Index of the second occurrence.
        index: usize,
    },
    /// A rep is malformed.
    #[error("rep {index}: {error}")]
    Rep {
        /// Rep index.
        index: usize,
        /// What is wrong with it.
        error: RepError,
    },
    /// `content_hash` differs from `reps[0].hash`.
    #[error("content hash differs from the first representation's hash")]
    ContentHashMismatch,
}

impl OfferError {
    /// True if the offer's id is valid, so the reply is `ClipAck{id, INVALID}`.
    pub fn has_valid_id(&self) -> bool {
        !matches!(self, OfferError::Id(_))
    }
}

/// `mime` uses only the canonical character set (05 §5.2: ASCII, no whitespace) and length.
/// Whether it is *the* canonical form of its MIME type is checked by the sync layer.
fn mime_ok(mime: &str) -> bool {
    !mime.is_empty()
        && mime.len() <= MAX_MIME_BYTES
        && mime.bytes().all(|b| b.is_ascii_graphic())
        && mime.contains('/')
}

/// Check one `ClipRep`.
pub fn clip_rep(rep: &ClipRep) -> Result<(), RepError> {
    if !mime_ok(&rep.mime) {
        return Err(RepError::Mime);
    }
    if rep.size == 0 {
        return Err(RepError::ZeroSize);
    }
    if rep.hash.len() != CONTENT_HASH_BYTES {
        return Err(RepError::HashLength(rep.hash.len()));
    }
    if let Some(data) = &rep.inline_data
        && u64::try_from(data.len()).ok() != Some(rep.size)
    {
        return Err(RepError::InlineLength);
    }
    Ok(())
}

/// Check a `ClipOffer`: the structural rules of 04 §4.4. Not checked here: origin vs sender
/// (`REJECTED_POLICY`), size and inline size vs the receiver's limits, the hash of inline data,
/// MIME canonical form, and whether the selected rep exists.
pub fn clip_offer(offer: &ClipOffer) -> Result<(), OfferError> {
    clip_item_id(offer.id.as_ref()).map_err(OfferError::Id)?;
    if offer.hlc == 0 {
        return Err(OfferError::ZeroHlc);
    }
    if offer.content_hash.len() != CONTENT_HASH_BYTES {
        return Err(OfferError::ContentHashLength(offer.content_hash.len()));
    }
    if offer.reps.is_empty() || offer.reps.len() > MAX_REPS {
        return Err(OfferError::RepCount(offer.reps.len()));
    }
    let mut mimes = BTreeSet::new();
    for (index, rep) in offer.reps.iter().enumerate() {
        clip_rep(rep).map_err(|error| OfferError::Rep { index, error })?;
        if !mimes.insert(rep.mime.as_str()) {
            return Err(OfferError::DuplicateMime { index });
        }
    }
    if offer.content_hash != offer.reps[0].hash {
        return Err(OfferError::ContentHashMismatch);
    }
    Ok(())
}

/// A `ClipRequest` is malformed (04 §4.4). Reply: `Error{BAD_REQUEST}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    /// The item id is missing or malformed.
    #[error("request id: {0}")]
    Id(ItemIdError),
    /// `mime` is empty, too long or has characters outside the canonical set.
    #[error("mime is not a canonical MIME string of at most {MAX_MIME_BYTES} bytes")]
    Mime,
    /// `transfer_id` is 0.
    #[error("transfer id is 0")]
    ZeroTransferId,
    /// `offset` is not 0 (resume is reserved in v1.0).
    #[error("offset is not 0")]
    NonZeroOffset,
}

/// Check a `ClipRequest`. Not checked here: whether the id and mime were offered
/// (`Error{NOT_AVAILABLE}`) and the per-connection transfer id order.
pub fn clip_request(req: &ClipRequest) -> Result<(), RequestError> {
    clip_item_id(req.id.as_ref()).map_err(RequestError::Id)?;
    if !mime_ok(&req.mime) {
        return Err(RequestError::Mime);
    }
    if req.transfer_id == 0 {
        return Err(RequestError::ZeroTransferId);
    }
    if req.offset != 0 {
        return Err(RequestError::NonZeroOffset);
    }
    Ok(())
}

/// A `FileOffer` is malformed (11 §11.2, §11.3). Reply: `Error{BAD_REQUEST}` for the ID, else
/// `FileAnswer{INVALID}`; the whole offer is refused. Never shows the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FileOfferError {
    /// `offer_id` is not [`FILE_OFFER_ID_BYTES`] long.
    #[error("offer id is not {FILE_OFFER_ID_BYTES} bytes")]
    Id,
    /// `files` is empty or has more than [`MAX_OFFER_FILES`] entries.
    #[error("{0} files, expected 1 to {MAX_OFFER_FILES}")]
    Count(usize),
    /// A name is not acceptable ([`file_name`]).
    #[error("file {index}: the name is not acceptable")]
    Name {
        /// Index of the file.
        index: usize,
    },
    /// A size is above [`MAX_FILE_SIZE`].
    #[error("file {index}: impossible size")]
    Size {
        /// Index of the file.
        index: usize,
    },
}

/// The ID of an offer in a file message, if it has the right length.
pub fn file_offer_id(id: &[u8]) -> Option<[u8; FILE_OFFER_ID_BYTES]> {
    id.try_into().ok()
}

/// A character that a file name must not contain (11 §11.3): separators, control characters,
/// line and paragraph separators, and bidirectional formatting, which makes a name look like
/// another one (`fdp.exe` for `exe.pdf`).
pub fn bad_file_name_char(c: char) -> bool {
    matches!(c,
        '/' | '\\'
        | '\u{2028}' | '\u{2029}'
        | '\u{061c}' | '\u{200e}' | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}')
        || c.is_control()
}

/// Is `name` acceptable as the name of an offered file (11 §11.3)? A name that is not is refused,
/// never repaired.
pub fn file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FILE_NAME_BYTES
        && name != "."
        && name != ".."
        && !name.chars().any(bad_file_name_char)
}

/// Is `name` acceptable in the path of an `FsRequest` or in a list (11 §11.10)? As [`file_name`],
/// and hidden names (a leading dot) are never asked for, listed or answered.
pub fn fs_name(name: &str) -> bool {
    file_name(name) && !name.starts_with('.')
}

/// Can an `FsRequest` name anything at all (11 §11.10)? The reply to one that cannot is the same as
/// for a place that does not exist.
pub fn fs_request(req: &FsRequest) -> bool {
    if req.folder == 0 {
        // The list of shared folders has no path and is no file.
        return req.path.is_empty() && !req.read && req.offset == 0;
    }
    req.path.len() <= MAX_FS_DEPTH
        && req.path.iter().all(|n| fs_name(n))
        && if req.read {
            !req.path.is_empty() && req.offset <= MAX_FILE_SIZE
        } else {
            req.offset == 0
        }
}

/// The kind of a listed entry, or `None` if the entry breaks a rule of 11 §11.10. `top`: it is in
/// the list of shared folders.
pub fn fs_entry(e: &FsEntry, top: bool) -> Option<FsEntryKind> {
    let kind = FsEntryKind::try_from(e.kind).ok()?;
    let ok = match kind {
        FsEntryKind::Unspecified => false,
        FsEntryKind::File => !top && e.size <= MAX_FILE_SIZE,
        FsEntryKind::Folder => !top || e.folder != 0,
    };
    (ok && fs_name(&e.name)).then_some(kind)
}

/// Check a `FileOffer`.
pub fn file_offer(offer: &FileOffer) -> Result<(), FileOfferError> {
    if file_offer_id(&offer.offer_id).is_none() {
        return Err(FileOfferError::Id);
    }
    if offer.files.is_empty() || offer.files.len() > MAX_OFFER_FILES {
        return Err(FileOfferError::Count(offer.files.len()));
    }
    for (index, f) in offer.files.iter().enumerate() {
        if !file_name(&f.name) {
            return Err(FileOfferError::Name { index });
        }
        if f.size > MAX_FILE_SIZE {
            return Err(FileOfferError::Size { index });
        }
    }
    Ok(())
}

/// A byte field has the wrong length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("field is {actual} bytes, expected {expected}")]
pub struct LengthError {
    /// Length received.
    pub actual: usize,
    /// Length required.
    pub expected: usize,
}

fn exact_len(bytes: &[u8], expected: usize) -> Result<(), LengthError> {
    if bytes.len() == expected {
        Ok(())
    } else {
        Err(LengthError {
            actual: bytes.len(),
            expected,
        })
    }
}

/// Check a `DiscoveryKeyUpdate` (04 §4.3). Reply: `Error{BAD_REQUEST}`.
pub fn discovery_key_update(upd: &DiscoveryKeyUpdate) -> Result<(), LengthError> {
    exact_len(&upd.disc_key, DISC_KEY_BYTES)
}

/// A pairing message is malformed (02 §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PairCheckError {
    /// `PairRequest.v` is not supported.
    #[error("unsupported pairing version {0}")]
    UnsupportedVersion(u32),
    /// `mac` is not [`PAIRING_MAC_BYTES`] long.
    #[error("mac is {0} bytes, expected {PAIRING_MAC_BYTES}")]
    MacLength(usize),
    /// `share` is not [`PAIRING_SHARE_BYTES`] long.
    #[error("share is {0} bytes, expected {PAIRING_SHARE_BYTES}")]
    ShareLength(usize),
    /// `disc_key` is not [`DISC_KEY_BYTES`] long.
    #[error("disc_key is {0} bytes, expected {DISC_KEY_BYTES}")]
    DiscKeyLength(usize),
    /// `name` is longer than [`MAX_NAME_BYTES`].
    #[error("name longer than {MAX_NAME_BYTES} bytes")]
    NameTooLong,
}

impl PairCheckError {
    /// The `PairReject` reason for this failure (02 §2.4).
    pub fn reject_reason(&self) -> PairRejectReason {
        match self {
            PairCheckError::UnsupportedVersion(_) => PairRejectReason::UnsupportedVersion,
            _ => PairRejectReason::BadRequest,
        }
    }
}

fn pair_mac(mac: &[u8]) -> Result<(), PairCheckError> {
    if mac.len() != PAIRING_MAC_BYTES {
        return Err(PairCheckError::MacLength(mac.len()));
    }
    Ok(())
}

fn code_share(share: &[u8]) -> Result<(), PairCheckError> {
    if share.len() != PAIRING_SHARE_BYTES {
        return Err(PairCheckError::ShareLength(share.len()));
    }
    Ok(())
}

fn pair_device(disc_key: &[u8], name: &str) -> Result<(), PairCheckError> {
    if disc_key.len() != DISC_KEY_BYTES {
        return Err(PairCheckError::DiscKeyLength(disc_key.len()));
    }
    // UTF-8 validity is already guaranteed by protobuf decoding.
    if name.len() > MAX_NAME_BYTES {
        return Err(PairCheckError::NameTooLong);
    }
    Ok(())
}

/// Checks 1 and 2 of 02 §2.4 on a `PairRequest`, in that order. Check 3 (the MAC) is crypto.
pub fn pair_request(req: &PairRequest) -> Result<(), PairCheckError> {
    if req.v != PAIRING_VERSION {
        return Err(PairCheckError::UnsupportedVersion(req.v));
    }
    pair_mac(&req.mac)?;
    pair_device(&req.disc_key, &req.name)
}

/// The structural checks of 02 §2.4 on a `PairAccept` (before the MAC check).
pub fn pair_accept(acc: &PairAccept) -> Result<(), PairCheckError> {
    pair_mac(&acc.mac)?;
    pair_device(&acc.disc_key, &acc.name)
}

/// Pairing with a code (02 §2.7): version, then the length of the share. Whether it is a valid
/// group element is crypto.
pub fn code_request(req: &PairRequest) -> Result<(), PairCheckError> {
    if req.v != PAIRING_VERSION_CODE {
        return Err(PairCheckError::UnsupportedVersion(req.v));
    }
    code_share(&req.share)
}

/// The length of `PairShare.share`.
pub fn pair_share(share: &PairShare) -> Result<(), PairCheckError> {
    code_share(&share.share)
}

/// The length of `PairConfirm.mac`.
pub fn pair_confirm(confirm: &PairConfirm) -> Result<(), PairCheckError> {
    pair_mac(&confirm.mac)
}

/// The device fields of a `PairComplete` with `v = 2` (02 §2.7).
pub fn code_complete(done: &PairComplete) -> Result<(), PairCheckError> {
    pair_device(&done.disc_key, &done.name)
}

/// The kind of a stream is unknown (or `UNSPECIFIED`). Reply:
/// `STOP_SENDING(UNKNOWN_STREAM_KIND)` (03 §3.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown stream kind {0}")]
pub struct UnknownStreamKind(pub i32);

/// The known kind of a `StreamHeader`. Whether that kind is negotiated is the caller's check.
pub fn stream_kind(hdr: &StreamHeader) -> Result<StreamKind, UnknownStreamKind> {
    match StreamKind::try_from(hdr.kind) {
        Ok(StreamKind::Unspecified) | Err(_) => Err(UnknownStreamKind(hdr.kind)),
        Ok(kind) => Ok(kind),
    }
}

/// `ClipOffer.sensitivity` as the receiver treats it: unknown values are `SENSITIVE` (04 §4.1).
pub fn sensitivity(value: i32) -> Sensitivity {
    Sensitivity::try_from(value).unwrap_or(Sensitivity::Sensitive)
}

/// `ClipOffer.source` as the receiver treats it: unknown values are `UNSPECIFIED` (04 §4.4).
pub fn clip_source(value: i32) -> ClipSource {
    ClipSource::try_from(value).unwrap_or(ClipSource::Unspecified)
}

/// `ClipOffer.ttl_seconds` clamped to [`MAX_TTL_SECONDS`] (0 stays 0 = no expiry).
pub fn ttl_seconds(value: u32) -> u32 {
    value.min(MAX_TTL_SECONDS)
}

/// Receive limits of a peer with defaults and clamping applied (04 §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveLimits {
    /// Largest `ClipRep.size` the peer accepts.
    pub max_clip_bytes: u64,
    /// Largest `inline_data` the peer accepts.
    pub max_inline_bytes: u32,
    /// Sustained `ClipOffer`s per second the peer accepts.
    pub max_offer_rate: u32,
    /// `ClipOffer` burst the peer accepts.
    pub max_offer_burst: u32,
}

impl Default for EffectiveLimits {
    fn default() -> Self {
        Self::from_wire(None)
    }
}

impl EffectiveLimits {
    /// `Hello.limits`: absent message or zero fields mean the defaults; values outside the
    /// valid range are clamped into it.
    pub fn from_wire(limits: Option<&Limits>) -> Self {
        let l = limits.cloned().unwrap_or_default();
        let or = |v: u32, d: u32| if v == 0 { d } else { v };
        Self {
            max_clip_bytes: if l.max_clip_bytes == 0 {
                receive::DEFAULT_MAX_CLIP_BYTES
            } else {
                l.max_clip_bytes.max(receive::MIN_MAX_CLIP_BYTES)
            },
            max_inline_bytes: or(l.max_inline_bytes, receive::DEFAULT_MAX_INLINE_BYTES)
                .clamp(receive::MIN_MAX_INLINE_BYTES, receive::MAX_MAX_INLINE_BYTES),
            max_offer_rate: or(l.max_offer_rate, receive::DEFAULT_MAX_OFFER_RATE),
            max_offer_burst: or(l.max_offer_burst, receive::DEFAULT_MAX_OFFER_BURST),
        }
    }
}

/// The longest prefix of `s` of at most `max` bytes that ends at a character boundary
/// (receivers truncate names and `app_version` this way, 04 §4.3).
pub fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> ClipItemId {
        ClipItemId {
            origin: vec![1; 16],
            counter: 1,
        }
    }

    fn offer() -> ClipOffer {
        ClipOffer {
            id: Some(id()),
            hlc: 1 << 16,
            content_hash: vec![2; 32],
            reps: vec![ClipRep {
                mime: "text/plain;charset=utf-8".into(),
                size: 3,
                hash: vec![2; 32],
                inline_data: Some(b"abc".to_vec()),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn valid_offer() {
        assert_eq!(clip_offer(&offer()), Ok(()));
    }

    #[test]
    fn offer_errors() {
        let mut o = offer();
        o.id = None;
        assert_eq!(clip_offer(&o), Err(OfferError::Id(ItemIdError::Missing)));
        assert!(!clip_offer(&o).unwrap_err().has_valid_id());

        let mut o = offer();
        o.id.as_mut().unwrap().origin.pop();
        assert_eq!(
            clip_offer(&o),
            Err(OfferError::Id(ItemIdError::OriginLength(15)))
        );
        let mut o = offer();
        o.id.as_mut().unwrap().counter = 0;
        assert_eq!(
            clip_offer(&o),
            Err(OfferError::Id(ItemIdError::ZeroCounter))
        );

        let mut o = offer();
        o.hlc = 0;
        assert_eq!(clip_offer(&o), Err(OfferError::ZeroHlc));
        assert!(clip_offer(&o).unwrap_err().has_valid_id());

        let mut o = offer();
        o.content_hash = vec![2; 31];
        assert_eq!(clip_offer(&o), Err(OfferError::ContentHashLength(31)));

        let mut o = offer();
        o.reps.clear();
        assert_eq!(clip_offer(&o), Err(OfferError::RepCount(0)));
        let mut o = offer();
        for i in 0..4 {
            let mut r = o.reps[0].clone();
            r.mime = format!("text/x{i}");
            o.reps.push(r);
        }
        assert_eq!(clip_offer(&o), Err(OfferError::RepCount(5)));

        let mut o = offer();
        o.reps.push(o.reps[0].clone());
        assert_eq!(clip_offer(&o), Err(OfferError::DuplicateMime { index: 1 }));

        let mut o = offer();
        o.content_hash = vec![3; 32];
        assert_eq!(clip_offer(&o), Err(OfferError::ContentHashMismatch));

        let rep_err = |f: fn(&mut ClipRep)| {
            let mut o = offer();
            f(&mut o.reps[0]);
            clip_offer(&o)
        };
        let rep = |error| Err(OfferError::Rep { index: 0, error });
        assert_eq!(rep_err(|r| r.mime.clear()), rep(RepError::Mime));
        assert_eq!(
            rep_err(|r| r.mime = "text/plain; x".into()),
            rep(RepError::Mime)
        );
        assert_eq!(rep_err(|r| r.mime = "a/".repeat(65)), rep(RepError::Mime));
        assert_eq!(rep_err(|r| r.size = 0), rep(RepError::ZeroSize));
        assert_eq!(rep_err(|r| r.hash = vec![]), rep(RepError::HashLength(0)));
        assert_eq!(rep_err(|r| r.size = 4), rep(RepError::InlineLength));
        assert_eq!(
            rep_err(|r| {
                r.inline_data = None;
                r.size = 1 << 40;
            }),
            Ok(())
        );
    }

    #[test]
    fn request_checks() {
        let ok = ClipRequest {
            id: Some(id()),
            mime: "text/plain;charset=utf-8".into(),
            transfer_id: 1,
            offset: 0,
        };
        assert_eq!(clip_request(&ok), Ok(()));
        let mut r = ok.clone();
        r.transfer_id = 0;
        assert_eq!(clip_request(&r), Err(RequestError::ZeroTransferId));
        let mut r = ok.clone();
        r.offset = 1;
        assert_eq!(clip_request(&r), Err(RequestError::NonZeroOffset));
        let mut r = ok.clone();
        r.mime.clear();
        assert_eq!(clip_request(&r), Err(RequestError::Mime));
        let mut r = ok;
        r.id = None;
        assert_eq!(
            clip_request(&r),
            Err(RequestError::Id(ItemIdError::Missing))
        );
    }

    #[test]
    fn file_names() {
        let long = "x".repeat(255);
        for ok in [
            "a",
            "a b.pdf",
            ".bashrc",
            "...",
            "Übersicht (1).tar.gz",
            "👩‍👧.png",
            "-rf",
            "~",
            &long,
        ] {
            assert!(file_name(ok), "{ok:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "/etc/passwd",
            "../x",
            "a/b",
            "a\\b",
            "a\0",
            "a\nb",
            "a\u{1b}[2J",
            "a\u{7f}",
            "a\u{85}",
            "a\u{2028}b",
            "invoice\u{202e}fdp.exe",
            "\u{2066}x",
            "a\u{200f}",
            "a\u{61c}",
            &"x".repeat(256),
            &"é".repeat(128),
        ] {
            assert!(!file_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn fs_checks() {
        let req = |folder, path: &[&str], read, offset| FsRequest {
            folder,
            path: path.iter().map(|s| (*s).into()).collect(),
            read,
            offset,
        };
        assert!(fs_request(&req(0, &[], false, 0)));
        assert!(fs_request(&req(7, &[], false, 0)));
        assert!(fs_request(&req(7, &["a"; 64], false, 0)));
        assert!(fs_request(&req(7, &["a", "b.txt"], true, MAX_FILE_SIZE)));
        for bad in [
            req(0, &["a"], false, 0),
            req(0, &[], true, 0),
            req(0, &[], false, 1),
            req(7, &[], true, 0),
            req(7, &["a"], false, 1),
            req(7, &["a"], true, MAX_FILE_SIZE + 1),
            req(7, &["a"; 65], false, 0),
            req(7, &["a", "..", "b"], false, 0),
            req(7, &["."], false, 0),
            req(7, &[""], false, 0),
            req(7, &["/etc"], true, 0),
            req(7, &["a/b"], true, 0),
            req(7, &["a\0"], true, 0),
            req(7, &[".ssh", "id"], true, 0),
        ] {
            assert!(!fs_request(&bad), "{bad:?}");
        }
        let entry = |name: &str, kind: FsEntryKind, size, folder| FsEntry {
            name: name.into(),
            kind: kind as i32,
            size,
            modified_ms: 0,
            folder,
        };
        use FsEntryKind::{File, Folder, Unspecified};
        assert_eq!(fs_entry(&entry("a", File, 5, 0), false), Some(File));
        assert_eq!(fs_entry(&entry("a", Folder, 0, 0), false), Some(Folder));
        assert_eq!(fs_entry(&entry("a", Folder, 0, 9), true), Some(Folder));
        for (bad, top) in [
            (entry("a", File, 5, 9), true),
            (entry("a", Folder, 0, 0), true),
            (entry("a", Unspecified, 0, 0), false),
            (entry("a", File, MAX_FILE_SIZE + 1, 0), false),
            (entry(".a", File, 5, 0), false),
            (entry("../a", File, 5, 0), false),
        ] {
            assert_eq!(fs_entry(&bad, top), None, "{bad:?}");
        }
        let mut odd = entry("a", File, 5, 0);
        odd.kind = 77;
        assert_eq!(fs_entry(&odd, false), None);
    }

    #[test]
    fn file_offer_checks() {
        use crate::v1::FileEntry;
        let entry = |name: &str, size| FileEntry {
            name: name.into(),
            size,
        };
        let offer = |files| FileOffer {
            offer_id: vec![1; 16],
            files,
        };
        assert_eq!(file_offer(&offer(vec![entry("a", 0); 128])), Ok(()));
        assert_eq!(file_offer(&offer(vec![entry("a", MAX_FILE_SIZE)])), Ok(()));
        assert_eq!(file_offer(&offer(vec![])), Err(FileOfferError::Count(0)));
        assert_eq!(
            file_offer(&offer(vec![entry("a", 0); 129])),
            Err(FileOfferError::Count(129))
        );
        assert_eq!(
            file_offer(&offer(vec![entry("a", 0), entry("../a", 0)])),
            Err(FileOfferError::Name { index: 1 })
        );
        assert_eq!(
            file_offer(&offer(vec![entry("a", MAX_FILE_SIZE + 1)])),
            Err(FileOfferError::Size { index: 0 })
        );
        let mut o = offer(vec![entry("a", 0)]);
        o.offer_id.pop();
        assert_eq!(file_offer(&o), Err(FileOfferError::Id));
        // The largest valid offer fits into a control frame.
        let big = crate::v1::Envelope {
            msg_id: u64::MAX,
            body: Some(crate::v1::envelope::Body::FileOffer(offer(vec![
                entry(
                    &"x".repeat(255),
                    MAX_FILE_SIZE
                );
                128
            ]))),
        };
        assert!(prost::Message::encoded_len(&big) < crate::limits::CONTROL_FRAME_CAP as usize);
    }

    #[test]
    fn pairing_checks_in_order() {
        let ok = PairRequest {
            v: 1,
            mac: vec![0; 32],
            name: "n".repeat(64),
            kind: 99,
            disc_key: vec![0; 32],
            ..Default::default()
        };
        assert_eq!(pair_request(&ok), Ok(()));
        let mut r = ok.clone();
        r.v = 2;
        r.mac.clear(); // version is checked first
        assert_eq!(pair_request(&r), Err(PairCheckError::UnsupportedVersion(2)));
        assert_eq!(
            pair_request(&r).unwrap_err().reject_reason(),
            PairRejectReason::UnsupportedVersion
        );
        let mut r = ok.clone();
        r.mac.pop();
        assert_eq!(pair_request(&r), Err(PairCheckError::MacLength(31)));
        let mut r = ok.clone();
        r.disc_key.push(0);
        assert_eq!(pair_request(&r), Err(PairCheckError::DiscKeyLength(33)));
        let mut r = ok;
        r.name.push('x');
        assert_eq!(pair_request(&r), Err(PairCheckError::NameTooLong));
        assert_eq!(
            pair_request(&r).unwrap_err().reject_reason(),
            PairRejectReason::BadRequest
        );
        let acc = PairAccept {
            mac: vec![0; 32],
            name: String::new(),
            kind: 0,
            disc_key: vec![0; 31],
        };
        assert_eq!(pair_accept(&acc), Err(PairCheckError::DiscKeyLength(31)));
    }

    #[test]
    fn code_checks() {
        let ok = PairRequest {
            v: 2,
            share: vec![0; 32],
            ..Default::default()
        };
        assert_eq!(code_request(&ok), Ok(()));
        assert_eq!(
            pair_request(&ok),
            Err(PairCheckError::UnsupportedVersion(2))
        );
        let mut r = ok.clone();
        r.v = 1;
        r.share.clear(); // version is checked first
        assert_eq!(code_request(&r), Err(PairCheckError::UnsupportedVersion(1)));
        let mut r = ok;
        r.share.push(0);
        assert_eq!(code_request(&r), Err(PairCheckError::ShareLength(33)));
        for (n, want) in [(0, false), (31, false), (32, true), (33, false)] {
            let b = vec![0; n];
            assert_eq!(pair_share(&PairShare { share: b.clone() }).is_ok(), want);
            assert_eq!(pair_confirm(&PairConfirm { mac: b.clone() }).is_ok(), want);
            let done = PairComplete {
                disc_key: b,
                ..Default::default()
            };
            assert_eq!(code_complete(&done).is_ok(), want);
        }
        let long = PairComplete {
            name: "n".repeat(65),
            disc_key: vec![0; 32],
            ..Default::default()
        };
        assert_eq!(code_complete(&long), Err(PairCheckError::NameTooLong));
    }

    #[test]
    fn small_rules() {
        let hdr = |kind| StreamHeader {
            kind,
            transfer_id: 1,
            size: 1,
        };
        assert_eq!(stream_kind(&hdr(1)), Ok(StreamKind::ClipPayload));
        assert_eq!(stream_kind(&hdr(0)), Err(UnknownStreamKind(0)));
        assert_eq!(stream_kind(&hdr(77)), Err(UnknownStreamKind(77)));
        assert_eq!(sensitivity(0), Sensitivity::Normal);
        assert_eq!(sensitivity(9), Sensitivity::Sensitive);
        assert_eq!(clip_source(9), ClipSource::Unspecified);
        assert_eq!(ttl_seconds(0), 0);
        assert_eq!(ttl_seconds(100_000), 86_400);
        assert_eq!(
            discovery_key_update(&DiscoveryKeyUpdate {
                disc_key: vec![0; 16],
                epoch_start: 0
            }),
            Err(LengthError {
                actual: 16,
                expected: 32
            })
        );
        assert_eq!(truncate_utf8("aé", 2), "a");
        assert_eq!(truncate_utf8("aé", 3), "aé");
    }

    #[test]
    fn limits_defaults_and_clamping() {
        let d = EffectiveLimits::default();
        assert_eq!(d.max_clip_bytes, 1 << 20);
        assert_eq!(d.max_inline_bytes, 16 << 10);
        assert_eq!((d.max_offer_rate, d.max_offer_burst), (2, 10));
        let l = EffectiveLimits::from_wire(Some(&Limits {
            max_clip_bytes: 5,
            max_inline_bytes: 1 << 20,
            max_offer_rate: 1,
            max_offer_burst: 0,
        }));
        assert_eq!(l.max_clip_bytes, 1024);
        assert_eq!(l.max_inline_bytes, 32 << 10);
        assert_eq!((l.max_offer_rate, l.max_offer_burst), (1, 10));
    }
}
