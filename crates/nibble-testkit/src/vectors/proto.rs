// SPDX-License-Identifier: GPL-3.0-or-later
//! Runners for the nibble-proto areas: framing and messages.

use std::collections::BTreeSet;

use bytes::BytesMut;
use nibble_proto::FrameDecoder;
use nibble_proto::message::{MESSAGE_NAMES, reencode_by_name};
use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage};
use serde_json::{Value, json};

use super::{Expect, VectorFile, hex, repo_root};

/// Result of a framing run: frames and rest, or the error kind.
fn run_framing(
    cap: u32,
    data: &[u8],
    fin: bool,
    chunk: usize,
    use_buf: bool,
) -> Result<Value, String> {
    let mut dec = FrameDecoder::new(cap);
    let mut frames = Vec::new();
    let mut boundary = 0;
    let mut fed = 0;
    let mut buf = BytesMut::new();
    for piece in data.chunks(chunk.max(1)) {
        if use_buf {
            buf.extend_from_slice(piece);
            fed += piece.len();
            loop {
                match dec.decode_buf(&mut buf) {
                    Ok(Some(f)) => {
                        frames.push(data_encoding::HEXLOWER.encode(&f));
                        boundary = fed - buf.len();
                    }
                    Ok(None) => break,
                    Err(e) => return Err(e.kind().into()),
                }
            }
        } else {
            let mut input = piece;
            loop {
                let before = input.len();
                match dec.decode(&mut input) {
                    Ok(Some(f)) => {
                        frames.push(data_encoding::HEXLOWER.encode(&f));
                        boundary = fed + (piece.len() - input.len());
                    }
                    Ok(None) => break,
                    Err(e) => return Err(e.kind().into()),
                }
                assert!(input.len() < before || before == 0);
            }
            fed += piece.len();
        }
        assert!(dec.allocated() <= cap as usize);
    }
    if fin {
        dec.finish().map_err(|e| e.kind().to_owned())?;
    }
    Ok(json!({ "frames": frames, "rest": data_encoding::HEXLOWER.encode(&data[boundary..]) }))
}

pub fn framing(f: &VectorFile) {
    let kinds: BTreeSet<&str> = f
        .vectors
        .iter()
        .filter_map(|v| match &v.expect {
            Expect::Error(k) => Some(k.as_str()),
            Expect::Output(_) => None,
        })
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from(["frame_too_large", "non_minimal_varint", "truncated"])
    );
    assert!(f.counts().0 > 0);
    for v in &f.vectors {
        let cap = u32::try_from(v.input["cap"].as_u64().expect("cap")).expect("cap fits u32");
        let data = hex(&v.input["data"]);
        let fin = v.input.get("fin").and_then(Value::as_bool).unwrap_or(false);
        let want = match &v.expect {
            Expect::Output(o) => Ok(o.clone()),
            Expect::Error(k) => Err(k.clone()),
        };
        // The result must not depend on how the bytes arrive.
        for chunk in [data.len(), 1, 2, 3, 7] {
            for use_buf in [false, true] {
                let got = run_framing(cap, &data, fin, chunk, use_buf);
                assert_eq!(got, want, "{} (chunk {chunk}, buf {use_buf})", v.id);
            }
        }
    }
}

fn pool() -> DescriptorPool {
    let root = repo_root().join("proto");
    let files: Vec<String> = std::fs::read_dir(root.join("nibble/v1"))
        .expect("proto dir")
        .map(|e| {
            format!(
                "nibble/v1/{}",
                e.expect("entry").file_name().to_string_lossy()
            )
        })
        .filter(|f| f.ends_with(".proto"))
        .collect();
    let fds = protox::compile(files, [root]).expect("schema compiles");
    DescriptorPool::from_file_descriptor_set(fds).expect("pool")
}

pub fn messages(f: &VectorFile) {
    let pool = pool();
    // Every message of the schema has a Rust name and the other way round.
    let schema: BTreeSet<String> = pool
        .all_messages()
        .filter(|m| !m.is_map_entry())
        .map(|m| m.full_name().to_owned())
        .collect();
    let ours: BTreeSet<String> = MESSAGE_NAMES.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(schema, ours, "MESSAGE_NAMES differ from proto/");

    let (pos, neg) = f.counts();
    assert!(pos > 0 && neg > 0);
    let mut covered = BTreeSet::new();
    for v in &f.vectors {
        let name = v.input["message"].as_str().expect("message");
        let desc = pool.get_message_by_name(name).expect("message in schema");
        covered.insert(name.to_owned());
        match (
            v.input.get("value_json"),
            v.input.get("encoding_pb"),
            &v.expect,
        ) {
            // Encode direction.
            (Some(value), None, Expect::Output(out)) => {
                let want = hex(&out["encoding_pb"]);
                let dm = DynamicMessage::deserialize(desc.clone(), value.clone())
                    .unwrap_or_else(|e| panic!("{}: {e}", v.id));
                assert_eq!(dm.encode_to_vec(), want, "{}: JSON encoding", v.id);
                // The prost types decode it, pass the stream checks and re-encode identically.
                let again = reencode_by_name(name, &want).expect("known name");
                assert_eq!(again, Ok(want.clone()), "{}: prost round trip", v.id);
                collect_nested(&dm, &mut covered);
            }
            // Decode direction.
            (None, Some(enc), expect) => {
                let bytes = hex(enc);
                let got = reencode_by_name(name, &bytes).expect("known name");
                match (got, expect) {
                    (Ok(canonical), Expect::Output(out)) => {
                        let dm =
                            DynamicMessage::decode(desc.clone(), &canonical[..]).expect("reflect");
                        let json = serde_json::to_value(&dm).expect("json");
                        assert_eq!(&json, &out["value_json"], "{}", v.id);
                    }
                    (Err(e), Expect::Error(kind)) => assert_eq!(e.kind(), kind, "{}", v.id),
                    (got, _) => panic!("{}: got {got:?}", v.id),
                }
            }
            _ => panic!("{}: malformed vector", v.id),
        }
    }
    let missing: Vec<_> = ours.difference(&covered).collect();
    assert!(missing.is_empty(), "messages without a vector: {missing:?}");
}

/// Record the types of all message values set in `dm`, recursively.
fn collect_nested(dm: &DynamicMessage, out: &mut BTreeSet<String>) {
    use prost_reflect::ReflectMessage;
    use prost_reflect::Value as V;
    out.insert(dm.descriptor().full_name().to_owned());
    for (_, value) in dm.fields() {
        match value {
            V::Message(m) => collect_nested(m, out),
            V::List(items) => {
                for i in items {
                    if let V::Message(m) = i {
                        collect_nested(m, out);
                    }
                }
            }
            _ => {}
        }
    }
}
