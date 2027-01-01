// SPDX-License-Identifier: GPL-3.0-or-later
//! Hand-written `Debug` for the messages that carry clipboard data, content hashes, MACs or
//! discovery keys, and for file names (07 §7.6: never logged). Those fields show only their length.

use std::fmt;

use crate::v1::{
    ClipOffer, ClipRep, DiscoveryKeyUpdate, FileEntry, FsEntry, FsRequest, PairAccept,
    PairComplete, PairConfirm, PairRequest,
};

/// Shows `<N bytes>` instead of the bytes.
struct Redacted(usize);

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} bytes>", self.0)
    }
}

impl fmt::Debug for ClipOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipOffer")
            .field("id", &self.id)
            .field("hlc", &self.hlc)
            .field("content_hash", &Redacted(self.content_hash.len()))
            .field("reps", &self.reps)
            .field("sensitivity", &self.sensitivity)
            .field("ttl_seconds", &self.ttl_seconds)
            .field("source", &self.source)
            .finish()
    }
}

impl fmt::Debug for ClipRep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipRep")
            .field("mime", &self.mime)
            .field("size", &self.size)
            .field("hash", &Redacted(self.hash.len()))
            .field(
                "inline_data",
                &self.inline_data.as_ref().map(|d| Redacted(d.len())),
            )
            .finish()
    }
}

impl fmt::Debug for DiscoveryKeyUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveryKeyUpdate")
            .field("disc_key", &Redacted(self.disc_key.len()))
            .field("epoch_start", &self.epoch_start)
            .finish()
    }
}

impl fmt::Debug for FileEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileEntry")
            .field("name", &Redacted(self.name.len()))
            .field("size", &self.size)
            .finish()
    }
}

impl fmt::Debug for FsEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FsEntry")
            .field("name", &Redacted(self.name.len()))
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for FsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FsRequest")
            .field("depth", &self.path.len())
            .field("read", &self.read)
            .field("offset", &self.offset)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for PairRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairRequest")
            .field("v", &self.v)
            .field("mac", &Redacted(self.mac.len()))
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("disc_key", &Redacted(self.disc_key.len()))
            .field("share", &self.share.len())
            .finish()
    }
}

impl fmt::Debug for PairAccept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairAccept")
            .field("mac", &Redacted(self.mac.len()))
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("disc_key", &Redacted(self.disc_key.len()))
            .finish()
    }
}

impl fmt::Debug for PairConfirm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairConfirm")
            .field("mac", &Redacted(self.mac.len()))
            .finish()
    }
}

impl fmt::Debug for PairComplete {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairComplete")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("disc_key", &Redacted(self.disc_key.len()))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use crate::v1::{ClipItemId, Envelope, envelope};

    use super::*;

    #[test]
    fn debug_hides_payload_hashes_and_keys() {
        let secret = vec![0xabu8; 32];
        let offer = ClipOffer {
            id: Some(ClipItemId {
                origin: vec![1; 16],
                counter: 1,
            }),
            hlc: 1,
            content_hash: secret.clone(),
            reps: vec![ClipRep {
                mime: "text/plain;charset=utf-8".into(),
                size: 6,
                hash: secret.clone(),
                inline_data: Some(b"s3cr3t".to_vec()),
            }],
            ..Default::default()
        };
        let env = Envelope {
            msg_id: 1,
            body: Some(envelope::Body::ClipOffer(offer)),
        };
        let pair = PairRequest {
            v: 1,
            mac: secret.clone(),
            name: "n".into(),
            kind: 0,
            disc_key: secret.clone(),
            ..Default::default()
        };
        let acc = PairAccept {
            mac: secret.clone(),
            disc_key: secret.clone(),
            ..Default::default()
        };
        let confirm = PairConfirm {
            mac: secret.clone(),
        };
        let done = PairComplete {
            disc_key: secret.clone(),
            ..Default::default()
        };
        let dk = DiscoveryKeyUpdate {
            disc_key: secret,
            epoch_start: 5,
        };
        let file = FileEntry {
            name: "s3cr3t.pdf".into(),
            size: 7,
        };
        assert_eq!(
            format!("{file:?}"),
            "FileEntry { name: <10 bytes>, size: 7 }"
        );
        let entry = FsEntry {
            name: "s3cr3t.pdf".into(),
            ..Default::default()
        };
        let request = FsRequest {
            path: vec!["s3cr3t.pdf".into()],
            ..Default::default()
        };
        let text = format!("{entry:?} {request:?}");
        assert!(!text.contains("s3cr3t"), "{text}");
        let text = format!("{env:?} {pair:?} {acc:?} {confirm:?} {done:?} {dk:?}");
        assert!(text.contains("<32 bytes>"));
        assert!(text.contains("<6 bytes>"));
        assert!(!text.contains("171"), "{text}"); // 0xab
        assert!(!text.contains("115, 51"), "{text}"); // "s3"
    }
}
