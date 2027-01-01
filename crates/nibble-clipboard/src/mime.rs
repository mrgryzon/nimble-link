// SPDX-License-Identifier: GPL-3.0-or-later
//! MIME constants and the pure helpers that work on MIME lists.

/// Our marker MIME (docs/protocol/05 §5.9). Content: `<origin base32>.<counter>` (ASCII).
/// A selection that offers it was written by a Nibble Link process on this machine.
pub const MARKER_MIME: &str = "application/x-nibble-origin";
/// Password-manager hint (KDE convention; KeePassXC, Bitwarden and others set it).
pub const SENSITIVE_HINT_MIME: &str = "x-kde-passwordManagerHint";
/// Content of the hint MIME that we write for a sensitive item.
pub const SENSITIVE_HINT_VALUE: &str = "secret";
/// The one text MIME the wire format uses (docs/protocol/05 §5.2).
pub const TEXT_UTF8_MIME: &str = "text/plain;charset=utf-8";

/// Text MIMEs we read, best first. Matched ASCII-case-insensitively and ignoring spaces around
/// `;`. X11 `STRING` (Latin-1) and `TEXT` (locale-dependent) are deliberately absent: they cannot
/// be decoded reliably, so a selection that offers only those is "no text".
pub const TEXT_MIMES_READ: [&str; 4] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain;charset=UTF-8",
    "text/plain",
];

/// Text MIMEs offered by `write_text`, in this order. Backends that need atoms (X11) or
/// MIME names (Wayland) offer exactly these, plus [`MARKER_MIME`] and, if sensitive,
/// [`SENSITIVE_HINT_MIME`].
pub const TEXT_MIMES_WRITE: [&str; 4] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "TEXT",
];

/// Image MIMEs we read and write, best first (docs/protocol/05 §5.2). The bytes are handed on as
/// they are: nothing here decodes or converts an image.
pub const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

fn norm(m: &str) -> String {
    m.chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Whether `list` offers `mime` (ASCII-case-insensitive, whitespace-insensitive).
pub fn offers(list: &[String], mime: &str) -> bool {
    let want = norm(mime);
    list.iter().any(|m| norm(m) == want)
}

/// The best text MIME in `list` to read, as spelled **in the list** (so it can be requested
/// verbatim), or `None` if the selection has no usable text form.
pub fn best_text_mime(list: &[String]) -> Option<&str> {
    TEXT_MIMES_READ.iter().find_map(|want| {
        let want = norm(want);
        list.iter().find(|m| norm(m) == want).map(String::as_str)
    })
}

/// The image MIME to read from `list`: as spelled **in the list** and in canonical form. `None` if
/// the selection has no image form, or has usable text: text wins (docs/protocol/05 §5.2).
pub fn best_image_mime(list: &[String]) -> Option<(&str, &'static str)> {
    if best_text_mime(list).is_some() {
        return None;
    }
    IMAGE_MIMES.iter().find_map(|want| {
        let found = list.iter().find(|m| norm(m) == *want)?;
        Some((found.as_str(), *want))
    })
}

/// Sensitivity of a selection, decided from its MIME list **before any content is read**
/// (docs/protocol/05 §5.8, Linux row: the list contains `x-kde-passwordManagerHint`).
///
/// Presence alone counts as sensitive, whatever the hint's value: the spec says "contains", and
/// treating an unknown value as normal could leak a secret, while the opposite only withholds
/// an item. Backends therefore never need to read the hint's content.
pub fn is_sensitive(list: &[String]) -> bool {
    offers(list, SENSITIVE_HINT_MIME)
}

/// Whether the selection carries our own marker (echo of a Nibble Link write on this machine).
pub fn has_marker(list: &[String]) -> bool {
    offers(list, MARKER_MIME)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn best_text_prefers_utf8_charset() {
        let m = l(&["text/plain", "UTF8_STRING", "text/plain;charset=utf-8"]);
        assert_eq!(best_text_mime(&m), Some("text/plain;charset=utf-8"));
    }

    #[test]
    fn best_text_order_and_spelling() {
        assert_eq!(
            best_text_mime(&l(&["text/plain", "UTF8_STRING"])),
            Some("UTF8_STRING")
        );
        assert_eq!(
            best_text_mime(&l(&["text/plain", "Text/Plain; charset=UTF-8"])),
            Some("Text/Plain; charset=UTF-8")
        );
        assert_eq!(best_text_mime(&l(&["text/plain"])), Some("text/plain"));
    }

    #[test]
    fn no_text_forms() {
        assert_eq!(best_text_mime(&l(&[])), None);
        assert_eq!(best_text_mime(&l(&["image/png", "STRING", "TEXT"])), None);
        assert_eq!(best_text_mime(&l(&["text/html"])), None);
        assert_eq!(best_text_mime(&l(&["text/plain;charset=iso-8859-1"])), None);
    }

    #[test]
    fn text_wins_over_images_and_png_over_the_rest() {
        let images = l(&["image/gif", "image/webp", "Image/PNG", "text/html"]);
        assert_eq!(best_image_mime(&images), Some(("Image/PNG", "image/png")));
        assert_eq!(
            best_image_mime(&l(&["image/gif", "image/jpeg"])),
            Some(("image/jpeg", "image/jpeg"))
        );
        assert_eq!(best_image_mime(&l(&["image/png", "UTF8_STRING"])), None);
        assert_eq!(best_image_mime(&l(&["image/png", "text/plain"])), None);
        assert_eq!(best_image_mime(&l(&["image/bmp", "image/svg+xml"])), None);
    }

    #[test]
    fn sensitivity_table() {
        let cases: [(&[&str], bool); 6] = [
            (&[], false),
            (&["text/plain"], false),
            (&["text/plain", "x-kde-passwordManagerHint"], true),
            (&["X-KDE-PASSWORDMANAGERHINT"], true),
            (&["x-kde-passwordManagerHint2"], false),
            (&["application/x-nibble-origin"], false),
        ];
        for (mimes, want) in cases {
            assert_eq!(is_sensitive(&l(mimes)), want, "{mimes:?}");
        }
    }

    #[test]
    fn marker_detection() {
        assert!(has_marker(&l(&["text/plain", MARKER_MIME])));
        assert!(!has_marker(&l(&["text/plain"])));
        assert!(!has_marker(&l(&["application/x-nibble-origin-2"])));
    }
}
