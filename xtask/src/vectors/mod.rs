// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask vectors [--check]`: (re)generate `testvectors/<area>.json` from the crates.
//!
//! One module per area. An area's generator builds its inputs and calls the real crate code
//! for the outputs. To add an area: write `vectors/<area>.rs` with an `AREA` constant, add it
//! to [`AREAS`] and add its row to docs/protocol/10 §10.3 and testvectors/README.md.
//!
//! Files not listed in [`AREAS`] are left alone.

mod content_hash;
mod device_id;
mod disc_tag;
mod framing;
mod hlc;
mod lww;
mod messages;
mod offer_decision;
mod pairing_code;
mod pairing_mac;
mod pairing_uri;

use std::path::Path;

use data_encoding::HEXLOWER;
use serde_json::{Map, Value, json};

use crate::{Result, repo_root};

/// One test-vector area (docs/protocol/10 §10.3).
pub struct Area {
    /// Area name; the file is `testvectors/<name>.json`.
    pub name: &'static str,
    /// Repository-relative link to the normative section.
    pub spec: &'static str,
    /// File description.
    pub description: &'static str,
    /// Produces the vectors, in file order.
    pub generate: fn(&Context) -> Result<Vec<Vector>>,
}

/// Shared inputs of the generators.
pub struct Context {
    /// The schema of `proto/nibble/v1`, for proto3 JSON.
    pub pool: prost_reflect::DescriptorPool,
}

/// Expected result of a vector.
pub enum Outcome {
    /// Positive vector.
    Output(Value),
    /// Negative vector: error kind.
    Error(&'static str),
}

/// One vector of an area file.
pub struct Vector {
    pub name: String,
    pub description: String,
    pub input: Value,
    pub outcome: Outcome,
}

impl Vector {
    pub fn new(name: &str, description: &str, input: Value, outcome: Outcome) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            input,
            outcome,
        }
    }

    fn to_json(&self) -> Value {
        let mut v = Map::new();
        v.insert("name".into(), json!(self.name));
        if !self.description.is_empty() {
            v.insert("description".into(), json!(self.description));
        }
        v.insert("input".into(), self.input.clone());
        match &self.outcome {
            Outcome::Output(out) => v.insert("output".into(), out.clone()),
            Outcome::Error(kind) => v.insert("error".into(), json!(kind)),
        };
        Value::Object(v)
    }
}

/// Lowercase hex, the byte encoding of the vector files (10 §10.1).
pub fn hex(bytes: &[u8]) -> Value {
    Value::String(HEXLOWER.encode(bytes))
}

const AREAS: &[Area] = &[
    framing::AREA,
    messages::AREA,
    hlc::AREA,
    lww::AREA,
    offer_decision::AREA,
    device_id::AREA,
    disc_tag::AREA,
    pairing_code::AREA,
    pairing_mac::AREA,
    pairing_uri::AREA,
    content_hash::AREA,
];

fn render(area: &Area, ctx: &Context) -> Result<String> {
    let vectors = (area.generate)(ctx)?;
    let mut names = std::collections::BTreeSet::new();
    for v in &vectors {
        if !names.insert(v.name.as_str()) {
            return Err(format!("{}: duplicate vector name {}", area.name, v.name).into());
        }
    }
    let file = json!({
        "$schema": "./schema/vectors.schema.json",
        "format": 1,
        "area": area.name,
        "spec": area.spec,
        "description": area.description,
        "vectors": vectors.iter().map(Vector::to_json).collect::<Vec<_>>(),
    });
    let mut text = serde_json::to_string_pretty(&file)?;
    text.push('\n');
    Ok(text)
}

pub fn run(check: bool) -> Result<()> {
    let root = repo_root();
    let ctx = Context {
        pool: crate::proto::descriptor_pool(&root)?,
    };
    let mut stale = Vec::new();
    for area in AREAS {
        let text = render(area, &ctx)?;
        let rel = format!("testvectors/{}.json", area.name);
        let path = root.join(&rel);
        if check {
            if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
                stale.push(rel);
            }
        } else {
            write_if_changed(&path, &text)?;
            println!("vectors: wrote {rel}");
        }
    }
    if stale.is_empty() {
        if check {
            println!("vectors: {} area file(s) up to date", AREAS.len());
        }
        Ok(())
    } else {
        for s in &stale {
            eprintln!("vectors: {s} is out of date");
        }
        Err("test vectors are stale; run `cargo xtask vectors` and review the diff".into())
    }
}

fn write_if_changed(path: &Path, text: &str) -> Result<()> {
    if std::fs::read_to_string(path).ok().as_deref() != Some(text) {
        std::fs::write(path, text)?;
    }
    Ok(())
}
