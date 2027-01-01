// SPDX-License-Identifier: GPL-3.0-or-later
//! `files.json`: the accepted offers whose files are not all there, offers that are over (so that a
//! repeated one is not stored twice), and unfinished files that could not be deleted yet.
//!
//! It is written before the first byte of an offer is, so every unfinished file has a record. Only
//! files named by a record are ever deleted, and only if the name has the exact form of
//! [`partial_name`].

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::fsutil;

const FILE: &str = "files.json";
const VERSION: u32 = 1;
/// 64 peers with 4 open offers of 128 long names fit.
const MAX_BYTES: u64 = 32 << 20;

/// The unfinished file number `index` of the offer with our random `tag`.
pub(crate) fn partial_name(tag: &str, index: usize) -> String {
    format!(".nibble-{tag}-{index}.part")
}

/// Has `name` exactly the form of [`partial_name`]?
pub(crate) fn is_partial_name(name: &str) -> bool {
    let Some((tag, index)) = name
        .strip_prefix(".nibble-")
        .and_then(|n| n.strip_suffix(".part"))
        .and_then(|n| n.split_once('-'))
    else {
        return false;
    };
    is_hex(tag, 16) && (1..=3).contains(&index.len()) && index.bytes().all(|b| b.is_ascii_digit())
}

fn is_hex(s: &str, bytes: usize) -> bool {
    s.len() == 2 * bytes && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let mut out = [0; N];
    if !is_hex(s, N) {
        return None;
    }
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RecordsFile {
    pub version: u32,
    pub open: Vec<OpenRecord>,
    pub over: Vec<OverRecord>,
    pub leftovers: Vec<Leftover>,
}

/// An accepted offer.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct OpenRecord {
    pub peer: String,
    pub offer: String,
    /// Names the unfinished files.
    pub tag: String,
    pub folder: String,
    /// Unix seconds of the last byte.
    pub touched: u64,
    pub files: Vec<FileRecord>,
    /// We copy the files from a shared folder; nobody offered them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyFrom>,
}

/// The folder at the other device that files are copied from (11 §11.11).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CopyFrom {
    /// ID of the shared folder.
    pub folder: u32,
    /// The names below it.
    pub path: Vec<String>,
}

impl std::fmt::Debug for OpenRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OpenRecord")
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct FileRecord {
    pub name: String,
    pub size: u64,
    /// `FileDoneStatus`, 0 while it is open.
    #[serde(default)]
    pub done: i32,
    /// The name it was stored under.
    #[serde(default)]
    pub stored: Option<String>,
}

/// An offer that is over.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct OverRecord {
    pub peer: String,
    pub offer: String,
    /// Hash of the offered list.
    pub list: String,
    /// The final `FileAnswerStatus`, or 0 if the files were transferred.
    pub answer: i32,
    /// `FileDoneStatus` of each file.
    pub done: Vec<i32>,
    pub at: u64,
}

/// An unfinished file to delete.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Leftover {
    pub folder: String,
    pub name: String,
    pub since: u64,
}

impl std::fmt::Debug for Leftover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Leftover")
    }
}

/// Reads and writes the file. Writing happens on several threads: an older state never replaces a
/// newer one.
#[derive(Debug)]
pub(crate) struct Records {
    path: PathBuf,
    written: Mutex<u64>,
}

impl Records {
    pub(crate) fn new(data_dir: &std::path::Path) -> Self {
        Records {
            path: data_dir.join(FILE),
            written: Mutex::new(0),
        }
    }

    /// Everything is checked again by the caller; what does not parse is moved aside.
    pub(crate) fn load(&self, problems: &mut Vec<String>) -> RecordsFile {
        let bytes = match fsutil::read_private(&self.path, MAX_BYTES) {
            Ok(None) => return RecordsFile::default(),
            Ok(Some(b)) => b,
            Err(e) => {
                problems.push(format!("{FILE}: {e}; ignored"));
                return RecordsFile::default();
            }
        };
        match serde_json::from_slice::<RecordsFile>(&bytes) {
            Ok(r) if r.version == VERSION => r,
            _ => {
                problems.push(format!("{FILE}: not valid; moved to {FILE}.corrupt"));
                crate::store::set_aside(&self.path);
                RecordsFile::default()
            }
        }
    }

    /// Write state number `seq`, unless a newer one is there. Blocks.
    pub(crate) fn save(&self, seq: u64, mut r: RecordsFile) -> Result<(), String> {
        let mut written = self.written.lock().unwrap_or_else(|p| p.into_inner());
        if seq <= *written {
            return Ok(());
        }
        r.version = VERSION;
        let data = serde_json::to_vec(&r).map_err(|_| format!("{FILE}: cannot be encoded"))?;
        fsutil::atomic_write(&self.path, &data).map_err(|e| format!("{FILE}: {e}"))?;
        *written = seq;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_names() {
        let tag = hex(&[0xab; 16]);
        assert!(is_partial_name(&partial_name(&tag, 0)));
        assert!(is_partial_name(&partial_name(&tag, 127)));
        for bad in [
            "",
            "a",
            ".nibble-.part",
            ".nibble-abab-1.part",
            &format!(".nibble-{tag}-.part"),
            &format!(".nibble-{tag}-1234.part"),
            &format!(".nibble-{tag}-+1.part"),
            &format!(".nibble-{tag}-1/2.part"),
            &format!(".nibble-{}-1.part", tag.to_uppercase()),
            &format!("../.nibble-{tag}-1.part"),
            &format!(".nibble-{tag}-1.part.txt"),
        ] {
            assert!(!is_partial_name(bad), "{bad:?}");
        }
        assert_eq!(unhex::<16>(&tag), Some([0xab; 16]));
        assert_eq!(unhex::<16>("zz"), None);
    }

    #[test]
    fn an_older_state_does_not_replace_a_newer_one() {
        let d = tempfile::tempdir().unwrap();
        let r = Records::new(d.path());
        let with = |n: u64| RecordsFile {
            leftovers: vec![Leftover {
                folder: "/x".into(),
                name: "n".into(),
                since: n,
            }],
            ..RecordsFile::default()
        };
        r.save(2, with(2)).unwrap();
        r.save(1, with(1)).unwrap();
        let mut problems = Vec::new();
        assert_eq!(r.load(&mut problems).leftovers[0].since, 2);
        std::fs::write(d.path().join(FILE), b"{").unwrap();
        assert!(r.load(&mut problems).leftovers.is_empty());
        assert_eq!(problems.len(), 1);
        assert!(d.path().join("files.json.corrupt").exists());
    }
}
