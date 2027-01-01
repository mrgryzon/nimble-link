// SPDX-License-Identifier: GPL-3.0-or-later
//! Numeric limits of the wire layer (docs/protocol/07 §7.1, 03 §3.6, 04).

/// Max frame body on the `nibble/1` control stream (`Envelope`), 03 §3.6.
/// Over it: close `FRAME_TOO_LARGE` (0x7).
pub const CONTROL_FRAME_CAP: u32 = 65_536;
/// Max frame body on the `nibble-pair/1` pairing stream (`PairEnvelope`), 03 §3.6.
/// Over it: close `PAIRING_FAILED` (0x11).
pub const PAIRING_FRAME_CAP: u32 = 4_096;
/// Max frame body of the `StreamHeader` that starts every other stream, 03 §3.6.
/// Over it: reset the stream `TOO_LARGE` (0x101).
pub const STREAM_HEADER_FRAME_CAP: u32 = 64;

/// Names (`display_name`, `PairRequest.name`, ...): at most this many bytes of UTF-8 (04 §4.3).
pub const MAX_NAME_BYTES: usize = 64;
/// `Hello.app_version`: receivers truncate beyond this many bytes (04 §4.3).
pub const MAX_APP_VERSION_BYTES: usize = 64;
/// `Error.detail`: ASCII, at most this many bytes (04 §4.3).
pub const MAX_ERROR_DETAIL_BYTES: usize = 256;

/// `Hello.caps` / `CapabilityUpdate.caps`: at most this many entries (04 §4.3).
pub const MAX_CAPS: usize = 32;
/// `Capability.name`: at most this many bytes (04 §4.3).
pub const MAX_CAP_NAME_BYTES: usize = 64;
/// `Capability.params`: at most this many entries (04 §4.3).
pub const MAX_CAP_PARAMS: usize = 8;
/// `Capability.params` keys and values: at most this many bytes each (04 §4.3).
pub const MAX_CAP_PARAM_BYTES: usize = 64;

/// `ClipItemId.origin`: exactly this many bytes (a device ID, 01 §1.3).
pub const DEVICE_ID_BYTES: usize = 16;
/// Content hashes (`ClipOffer.content_hash`, `ClipRep.hash`): exactly this many bytes (05 §5.2).
pub const CONTENT_HASH_BYTES: usize = 32;
/// Pairing MACs (`mac_I`, `mac_R`): exactly this many bytes (02 §2.4).
pub const PAIRING_MAC_BYTES: usize = 32;
/// Discovery keys: exactly this many bytes (06).
pub const DISC_KEY_BYTES: usize = 32;
/// `ClipOffer.reps`: at most this many entries (04 §4.4).
pub const MAX_REPS: usize = 4;
/// `ClipRep.mime` / `ClipRequest.mime`: at most this many bytes (04 §4.4).
pub const MAX_MIME_BYTES: usize = 128;
/// `ClipOffer.ttl_seconds` is clamped to this (04 §4.4).
pub const MAX_TTL_SECONDS: u32 = 86_400;
/// `offer_id` of the file messages: exactly this many bytes (11 §11.2).
pub const FILE_OFFER_ID_BYTES: usize = 16;
/// `FileOffer.files`: at most this many entries (11 §11.2).
pub const MAX_OFFER_FILES: usize = 128;
/// `FileEntry.name`: at most this many bytes of UTF-8 (11 §11.3).
pub const MAX_FILE_NAME_BYTES: usize = 255;
/// `FileEntry.size`: at most this (what a file offset can express, 11 §11.2).
pub const MAX_FILE_SIZE: u64 = i64::MAX as u64;
/// The BLAKE3 hash at the end of a `FILE` stream: this many bytes (11 §11.5).
pub const FILE_HASH_BYTES: usize = 32;
/// Max frame body of the `FsRequest` on an `FS_RPC` stream (03 §3.6).
pub const FS_REQUEST_FRAME_CAP: u32 = 32_768;
/// Max frame body of an `FsReply` on an `FS_RPC` stream (03 §3.6).
pub const FS_REPLY_FRAME_CAP: u32 = 65_536;
/// `FsRequest.path`: at most this many names (11 §11.10).
pub const MAX_FS_DEPTH: usize = 64;
/// One list of an `FS_RPC` stream: at most this many entries in all (11 §11.10).
pub const MAX_FS_ENTRIES: usize = 10_000;
/// `PairRequest.v` of pairing with a QR code or link (02 §2.4).
pub const PAIRING_VERSION: u32 = 1;
/// `PairRequest.v` of pairing with an 8-digit code (02 §2.7).
pub const PAIRING_VERSION_CODE: u32 = 2;
/// PAKE shares (`PairRequest.share`, `PairShare.share`): exactly this many bytes (02 §2.7).
pub const PAIRING_SHARE_BYTES: usize = 32;

/// Defaults and valid ranges of `Limits` (04 §4.3, 07 §7.1).
pub mod receive {
    /// Default `max_clip_bytes`: 1 MiB.
    pub const DEFAULT_MAX_CLIP_BYTES: u64 = 1 << 20;
    /// Smallest valid `max_clip_bytes`: 1 KiB.
    pub const MIN_MAX_CLIP_BYTES: u64 = 1 << 10;
    /// Default `max_inline_bytes`: 16 KiB.
    pub const DEFAULT_MAX_INLINE_BYTES: u32 = 16 << 10;
    /// Smallest valid `max_inline_bytes`: 1 KiB.
    pub const MIN_MAX_INLINE_BYTES: u32 = 1 << 10;
    /// Largest valid `max_inline_bytes`: 32 KiB.
    pub const MAX_MAX_INLINE_BYTES: u32 = 32 << 10;
    /// Default `max_offer_rate` (offers per second).
    pub const DEFAULT_MAX_OFFER_RATE: u32 = 2;
    /// Default `max_offer_burst`.
    pub const DEFAULT_MAX_OFFER_BURST: u32 = 10;
}
