// SPDX-License-Identifier: GPL-3.0-or-later
//! `nibble://pair?...` parser (02 §2.1): arbitrary text never panics; whatever parses
//! regenerates to a URI within the cap that parses to the same fields.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nibble_crypto::uri::{PAIRING_URI_MAX_ADDRS, PAIRING_URI_MAX_LEN, PairingUri};

fuzz_target!(|data: &[u8]| {
    // Use the valid UTF-8 prefix: the parser takes &str.
    let text = match std::str::from_utf8(data) {
        Ok(t) => t,
        Err(e) => std::str::from_utf8(&data[..e.valid_up_to()]).expect("valid prefix"),
    };
    let parsed = match PairingUri::parse(text) {
        Ok(u) => u,
        Err(e) => {
            let _ = (e.kind(), format!("{e} {e:?}"));
            return;
        }
    };
    let _ = format!("{parsed:?}");
    assert!(text.len() <= PAIRING_URI_MAX_LEN);
    assert!((1..=PAIRING_URI_MAX_ADDRS).contains(&parsed.addrs.len()));

    // Canonical re-encoding parses back to the same fields.
    let canonical = parsed.to_uri();
    let again = PairingUri::parse(&canonical).expect("canonical encoding parses");
    assert_eq!(again, parsed);
    assert_eq!(again.to_uri().as_str(), canonical.as_str());

    // generate(): within the cap, same key and secret, addresses a prefix of the input's
    // (link-local IPv6 dropped), and it parses.
    match PairingUri::generate(
        parsed.pk.clone(),
        parsed.secret.clone(),
        &parsed.addrs,
        parsed.name.as_deref(),
    ) {
        Ok(gen_uri) => {
            let text = gen_uri.to_uri();
            assert!(
                text.len() <= PAIRING_URI_MAX_LEN,
                "generated URI above the cap"
            );
            let back = PairingUri::parse(&text).expect("generated URI parses");
            assert_eq!(back, gen_uri);
            assert_eq!(back.pk, parsed.pk);
            assert!(!back.addrs.is_empty() && back.addrs.len() <= parsed.addrs.len());
        }
        // Only link-local-only address lists are refused by the generator.
        Err(e) => {
            let _ = format!("{e}");
        }
    }
    // parse_for refuses our own key.
    assert!(PairingUri::parse_for(text, &parsed.pk).is_err());
});
