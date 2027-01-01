// SPDX-License-Identifier: GPL-3.0-or-later
//! File names (11 §11.3, §11.6): what we offer, and under which names we store.

use nibble_proto::limits::MAX_FILE_NAME_BYTES;
use nibble_proto::validate::{bad_file_name_char, file_name};

/// A longer "extension" is part of the name.
const MAX_EXTENSION: usize = 16;

/// `name` with everything replaced that a receiver would refuse.
pub fn sendable_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if bad_file_name_char(c) { '_' } else { c })
        .collect();
    let (stem, ext) = split(&clean);
    let name = format!("{}{ext}", cut(stem, MAX_FILE_NAME_BYTES - ext.len()));
    if file_name(&name) {
        name
    } else {
        "file".to_owned()
    }
}

/// The name to store a file under, at the `n`th try (0: without a number), in at most `max`
/// bytes. `name` has passed [`file_name`].
pub fn stored_name(name: &str, n: u32, max: usize) -> String {
    // Not hidden.
    let dot = if name.starts_with('.') { "_" } else { "" };
    let name = format!("{dot}{name}");
    let (stem, ext) = split(&name);
    let number = if n == 0 {
        String::new()
    } else {
        format!(" ({n})")
    };
    let room = max.saturating_sub(ext.len() + number.len());
    format!("{}{number}{ext}", cut(stem, room))
}

/// Stem and extension (with its dot, `.tar.gz` as one). A leading dot starts no extension.
fn split(name: &str) -> (&str, &str) {
    let ext = |s: &str| match s.rfind('.') {
        Some(i) if i > 0 && s.len() - i <= MAX_EXTENSION => i,
        _ => s.len(),
    };
    let mut at = ext(name);
    if at < name.len() && name[..at].ends_with(".tar") && at > 4 {
        at -= 4;
    }
    name.split_at(at)
}

fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_go_before_the_extension() {
        let n = |name, n| stored_name(name, n, 255);
        assert_eq!(n("a.pdf", 0), "a.pdf");
        assert_eq!(n("a.pdf", 2), "a (2).pdf");
        assert_eq!(n("a.tar.gz", 1), "a (1).tar.gz");
        assert_eq!(n("README", 1), "README (1)");
        assert_eq!(n(".bashrc", 0), "_.bashrc");
        assert_eq!(n(".bashrc", 1), "_ (1).bashrc");
        assert_eq!(n("...", 0), "_...");
        assert_eq!(
            n("v1.2 of a long sentence", 1),
            "v1.2 of a long sentence (1)"
        );
    }

    #[test]
    fn long_names_keep_number_and_extension() {
        let long = format!("{}.pdf", "é".repeat(125));
        assert_eq!(long.len(), 254);
        for n in [0, 1, 999] {
            for max in [255, 143, 64] {
                let s = stored_name(&long, n, max);
                assert!(s.len() <= max, "{} > {max}", s.len());
                assert!(s.ends_with(".pdf"));
                assert_eq!(s.contains(" ("), n > 0);
                assert!(file_name(&s));
            }
        }
        let dot = format!(".{}", "x".repeat(254));
        assert_eq!(stored_name(&dot, 0, 255).len(), 255);
    }

    #[test]
    fn names_we_offer_are_acceptable() {
        for name in [
            "a.pdf",
            "",
            ".",
            "..",
            "a\\b.txt",
            "a\nb",
            "x\u{202e}fdp.exe",
            &"é".repeat(300),
            &format!("{}.jpeg", "x".repeat(400)),
        ] {
            assert!(file_name(&sendable_name(name)), "{name:?}");
        }
        assert_eq!(sendable_name("a.pdf"), "a.pdf");
        assert_eq!(sendable_name("a\\b.txt"), "a_b.txt");
        assert!(sendable_name(&format!("{}.jpeg", "x".repeat(400))).ends_with(".jpeg"));
    }
}
