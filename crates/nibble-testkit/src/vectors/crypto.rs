// SPDX-License-Identifier: GPL-3.0-or-later
//! Runners for the nibble-crypto areas: device-id, disc-tag, pairing-code, pairing-mac,
//! pairing-uri, content-hash.

use data_encoding::HEXLOWER;
use nibble_crypto::code::{code_respond, run_for_vectors};
use nibble_crypto::{
    ChannelBinding, DiscKey, PairingCode, PairingSecret, PairingTranscript, PairingUri, PublicKey,
};
use serde_json::json;

use super::{VectorFile, hex};

pub fn device_id(f: &VectorFile) {
    for v in &f.vectors {
        let got = match PublicKey::from_bytes(&hex(&v.input["pk"])) {
            Ok(pk) => json!({
                "device_id": HEXLOWER.encode(pk.device_id().as_bytes()),
                "device_id_b32": pk.device_id().to_string(),
                "fingerprint_text": pk.fingerprint().full(),
            }),
            Err(e) => json!(e.kind()),
        };
        assert_eq!(got, v.want(), "{}", v.id);
        // The machine form parses back.
        if let super::Expect::Output(out) = &v.expect {
            let b32 = out["device_id_b32"].as_str().unwrap();
            assert_eq!(
                nibble_crypto::DeviceId::parse(b32).unwrap().to_string(),
                b32,
                "{}",
                v.id
            );
        }
    }
    let (p, n) = f.counts();
    assert!(
        p >= 3 && n >= 3,
        "device-id needs positive and negative vectors"
    );
    for kind in ["invalid_length", "invalid_key"] {
        assert!(f.has_error(kind), "no device-id vector for {kind}");
    }
}

pub fn disc_tag(f: &VectorFile) {
    for v in &f.vectors {
        let key = DiscKey::from_bytes(&hex(&v.input["disc_key"])).expect("32 bytes");
        let epoch: u64 = v.input["epoch"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            nibble_crypto::disc_tag(&key, epoch).as_str(),
            v.want()["tag_text"].as_str().unwrap(),
            "{}",
            v.id
        );
    }
}

pub fn pairing_code(f: &VectorFile) {
    for v in &f.vectors {
        let i = &v.input;
        let code = PairingCode::parse(i["code_text"].as_str().unwrap()).unwrap();
        let e = ChannelBinding::from_bytes(hex(&i["exporter"]).try_into().unwrap());
        let pk_r = PublicKey::from_bytes(&hex(&i["pk_r"])).unwrap();
        let pk_i = PublicKey::from_bytes(&hex(&i["pk_i"])).unwrap();
        let got = if i.get("share_i").is_some() {
            match code_respond(&code, &e, &pk_r, &pk_i, &hex(&i["share_i"])) {
                Ok(_) => json!("accepted"),
                Err(_) => json!("invalid_share"),
            }
        } else {
            let scalar = |k: &str| hex(&i[k]).try_into().unwrap();
            let run = run_for_vectors(
                &code,
                &e,
                &pk_r,
                &pk_i,
                scalar("scalar_i"),
                scalar("scalar_r"),
            );
            json!({
                "share_i": HEXLOWER.encode(&run.share_i),
                "share_r": HEXLOWER.encode(&run.share_r),
                "isk": HEXLOWER.encode(&run.isk),
                "mac_i": HEXLOWER.encode(run.mac_i.as_bytes()),
                "mac_r": HEXLOWER.encode(run.mac_r.as_bytes()),
            })
        };
        assert_eq!(got, v.want(), "{}", v.id);
    }
    let (p, n) = f.counts();
    assert!(p >= 4 && n >= 4, "pairing-code needs both kinds");
}
pub fn pairing_mac(f: &VectorFile) {
    for v in &f.vectors {
        let i = &v.input;
        let s = PairingSecret::from_bytes(&hex(&i["s"])).unwrap();
        let e = ChannelBinding::from_bytes(hex(&i["exporter"]).try_into().unwrap());
        let pk_r = PublicKey::from_bytes(&hex(&i["pk_r"])).unwrap();
        let pk_i = PublicKey::from_bytes(&hex(&i["pk_i"])).unwrap();
        let t = PairingTranscript {
            secret: &s,
            binding: &e,
            pk_r: &pk_r,
            pk_i: &pk_i,
        };
        let out = v.want();
        let (mi, mr) = (hex(&out["mac_i"]), hex(&out["mac_r"]));
        assert_eq!(t.mac_i().as_bytes().as_slice(), mi, "{}: mac_i", v.id);
        assert_eq!(t.mac_r().as_bytes().as_slice(), mr, "{}: mac_r", v.id);
        assert!(t.verify_mac_i(&mi) && t.verify_mac_r(&mr), "{}", v.id);
        assert!(
            !t.verify_mac_i(&mr) && !t.verify_mac_r(&mi),
            "{}: roles",
            v.id
        );
    }
}

pub fn pairing_uri(f: &VectorFile) {
    for v in &f.vectors {
        let uri = v.input["uri_text"].as_str().unwrap();
        let got = match PairingUri::parse(uri) {
            Ok(p) => {
                let mut out = json!({
                    "v": 1,
                    "pk": HEXLOWER.encode(p.pk.as_bytes()),
                    "s": HEXLOWER.encode(p.secret.as_bytes()),
                    "addrs": p.addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                });
                if let Some(n) = &p.name {
                    out["name_text"] = json!(n);
                }
                out["canonical"] = json!(p.to_uri().as_str() == uri);
                out
            }
            Err(e) => json!(e.kind()),
        };
        assert_eq!(got, v.want(), "{}", v.id);
    }
    // Every error kind of 10 §10.3 is covered.
    for kind in [
        "bad_scheme",
        "too_long",
        "bad_escape",
        "duplicate_param",
        "missing_param",
        "unsupported_version",
        "bad_key",
        "bad_secret",
        "bad_address",
        "bad_name",
    ] {
        assert!(f.has_error(kind), "no pairing-uri vector for {kind}");
    }
}

pub fn content_hash(f: &VectorFile) {
    for v in &f.vectors {
        let mime = v.input["mime_text"].as_str().unwrap();
        let got = match nibble_crypto::content_hash(mime, &hex(&v.input["data"])) {
            Ok(h) => json!({ "hash": HEXLOWER.encode(h.as_bytes()) }),
            Err(e) => json!(e.kind()),
        };
        assert_eq!(got, v.want(), "{}", v.id);
    }
    for kind in ["invalid_utf8", "empty"] {
        assert!(f.has_error(kind), "no content-hash vector for {kind}");
    }
}
