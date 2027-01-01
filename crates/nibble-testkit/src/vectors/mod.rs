// SPDX-License-Identifier: GPL-3.0-or-later
//! Loader and runner for `testvectors/*.json` (docs/protocol/10 §10.1–10.3).
//!
//! [`load_all`] reads every file in the directory and checks the file format; [`runners`] maps
//! an area to the function that runs each of its vectors through the real crate code. The
//! `vectors` integration test fails when a file has no runner or an area of the 10.3 table that
//! has a file has none.

mod crypto;
mod proto;
mod sync;

use std::collections::BTreeSet;
use std::path::PathBuf;

use data_encoding::HEXLOWER_PERMISSIVE;
use serde_json::{Value, json};

/// The expected result of a vector: exactly one of `output` and `error` (10 §10.1).
#[derive(Debug, Clone, PartialEq)]
pub enum Expect {
    /// Positive: `output`.
    Output(Value),
    /// Negative: the `error` kind.
    Error(String),
}

/// One vector of a file.
#[derive(Debug, Clone)]
pub struct Vector {
    /// `area/name`, as test output refers to it.
    pub id: String,
    /// `name` within the file.
    pub name: String,
    /// The `input` object.
    pub input: Value,
    /// The expectation.
    pub expect: Expect,
}

impl Vector {
    /// The expectation as JSON: the `output` object, or the `error` kind as a string.
    pub fn want(&self) -> Value {
        match &self.expect {
            Expect::Output(o) => o.clone(),
            Expect::Error(k) => json!(k),
        }
    }
}

/// A loaded and format-checked `testvectors/<area>.json`.
#[derive(Debug, Clone)]
pub struct VectorFile {
    /// The `area` (also the file name).
    pub area: String,
    /// The `spec` link.
    pub spec: String,
    /// Its vectors, in file order.
    pub vectors: Vec<Vector>,
}

impl VectorFile {
    /// Number of (positive, negative) vectors.
    pub fn counts(&self) -> (usize, usize) {
        let pos = self
            .vectors
            .iter()
            .filter(|v| matches!(v.expect, Expect::Output(_)))
            .count();
        (pos, self.vectors.len() - pos)
    }

    /// Whether some vector expects the error `kind`.
    pub fn has_error(&self, kind: &str) -> bool {
        self.vectors
            .iter()
            .any(|v| matches!(&v.expect, Expect::Error(k) if k == kind))
    }
}

/// The repository root.
pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The `testvectors/` directory.
pub fn dir() -> PathBuf {
    repo_root().join("testvectors")
}

/// Parse and check one file (format 1, area = file name, unique `[a-z0-9-]+` names, exactly one
/// of `output` and `error` per vector, an existing `spec` target). Panics with the reason.
pub fn parse(file_stem: &str, text: &str) -> VectorFile {
    let f: Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("{file_stem}: {e}"));
    assert_eq!(f["format"], 1, "{file_stem}: format must be 1");
    let area = f["area"]
        .as_str()
        .unwrap_or_else(|| panic!("{file_stem}: area"));
    assert_eq!(
        area, file_stem,
        "{file_stem}: area differs from the file name"
    );
    let spec = f["spec"].as_str().unwrap_or_else(|| panic!("{area}: spec"));
    let spec_path = spec.split('#').next().unwrap();
    assert!(
        repo_root().join(spec_path).exists(),
        "{area}: spec target {spec_path} does not exist"
    );
    let vs = f["vectors"]
        .as_array()
        .unwrap_or_else(|| panic!("{area}: vectors"));
    assert!(!vs.is_empty(), "{area}: no vectors");
    let mut names = BTreeSet::new();
    let vectors = vs
        .iter()
        .map(|v| {
            let name = v["name"].as_str().unwrap_or_else(|| panic!("{area}: name"));
            assert!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{area}/{name}: name must match [a-z0-9-]+"
            );
            assert!(
                names.insert(name.to_owned()),
                "{area}: duplicate name {name}"
            );
            assert!(
                v["input"].is_object(),
                "{area}/{name}: input must be an object"
            );
            let expect = match (v.get("output"), v.get("error")) {
                (Some(o), None) => Expect::Output(o.clone()),
                (None, Some(e)) => Expect::Error(
                    e.as_str()
                        .unwrap_or_else(|| panic!("{area}/{name}: error must be a string"))
                        .to_owned(),
                ),
                _ => panic!("{area}/{name}: exactly one of output and error"),
            };
            Vector {
                id: format!("{area}/{name}"),
                name: name.to_owned(),
                input: v["input"].clone(),
                expect,
            }
        })
        .collect();
    VectorFile {
        area: area.to_owned(),
        spec: spec.to_owned(),
        vectors,
    }
}

/// Every `testvectors/*.json`, sorted by area.
pub fn load_all() -> Vec<VectorFile> {
    let mut stems: Vec<String> = std::fs::read_dir(dir())
        .expect("testvectors directory")
        .filter_map(|e| {
            let p = e.expect("entry").path();
            (p.extension().is_some_and(|x| x == "json"))
                .then(|| p.file_stem().unwrap().to_string_lossy().into_owned())
        })
        .collect();
    stems.sort();
    stems
        .iter()
        .map(|s| {
            let path = dir().join(format!("{s}.json"));
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            parse(s, &text)
        })
        .collect()
}

/// The areas named in the table of docs/protocol/10 §10.3 (first column, in backticks).
pub fn documented_areas() -> Vec<String> {
    let text = std::fs::read_to_string(repo_root().join("docs/protocol/10-test-vectors.md"))
        .expect("docs/protocol/10-test-vectors.md");
    let section = text.split("## 10.3").nth(1).expect("section 10.3");
    section
        .lines()
        .filter_map(|l| l.strip_prefix("| `"))
        .filter_map(|l| l.split('`').next())
        .map(str::to_owned)
        .collect()
}

/// A function that runs every vector of one area through the real code and panics, naming the
/// vector (`area/name`), on the first difference.
pub type Runner = fn(&VectorFile);

/// The area to runner table. Adding a file to `testvectors/` without a line here fails the
/// `vectors` test.
pub fn runners() -> Vec<(&'static str, Runner)> {
    vec![
        ("device-id", crypto::device_id),
        ("disc-tag", crypto::disc_tag),
        ("pairing-code", crypto::pairing_code),
        ("pairing-mac", crypto::pairing_mac),
        ("pairing-uri", crypto::pairing_uri),
        ("content-hash", crypto::content_hash),
        ("framing", proto::framing),
        ("messages", proto::messages),
        ("hlc", sync::hlc),
        ("lww", sync::lww),
        ("offer-decision", sync::offer_decision),
    ]
}

/// Decode a hex field.
pub fn hex(v: &Value) -> Vec<u8> {
    HEXLOWER_PERMISSIVE
        .decode(v.as_str().expect("hex string").as_bytes())
        .expect("valid hex")
}

/// Parse a decimal-string 64-bit field.
pub fn u64_str(v: &Value) -> u64 {
    v.as_str().expect("decimal string").parse().expect("u64")
}
