// SPDX-License-Identifier: GPL-3.0-or-later
//! Output helpers: sanitising untrusted text, the terminal QR code, tables and ages.

use qrcode::{Color, EcLevel, QrCode};

/// Longest text we print for a peer-supplied name (the wire limit is 64 bytes).
const MAX_SHOWN_CHARS: usize = 64;

fn is_bidi_or_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// Peer-supplied text made safe for a terminal (02 §2.4): control characters (including
/// escape, newline and tab), bidi overrides and zero-width characters are removed.
pub fn clean(s: &str) -> String {
    clean_file_name(s).chars().take(MAX_SHOWN_CHARS).collect()
}

/// [`clean`] for the name of a file, which is shown whole: the user has to type it.
pub fn clean_file_name(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !is_bidi_or_invisible(*c))
        .collect()
}

/// Received clipboard text in line mode: one record per line, so line breaks become `\n`
/// (and `\r` becomes `\r`, backslash stays itself). Use `--stdin-nul` for exact text.
pub fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

/// Render `text` as a QR code with half-block characters, black on white (so it scans on
/// light and dark terminals), with a 4-module quiet zone. `None` if it does not fit a QR code.
pub fn qr_lines(text: &str) -> Option<Vec<String>> {
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::L).ok()?;
    let w = code.width();
    let colors = code.to_colors();
    const QUIET: usize = 4;
    let side = w + 2 * QUIET;
    let dark = |x: usize, y: usize| -> bool {
        if x < QUIET || y < QUIET || x >= QUIET + w || y >= QUIET + w {
            return false;
        }
        colors[(y - QUIET) * w + (x - QUIET)] == Color::Dark
    };
    let mut lines = Vec::new();
    let mut y = 0;
    while y < side {
        let mut line = String::from("\x1b[30;47m");
        for x in 0..side {
            line.push(match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '\u{2588}',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (false, false) => ' ',
            });
        }
        line.push_str("\x1b[0m");
        lines.push(line);
        y += 2;
    }
    Some(lines)
}

/// Lower-case name of a device kind.
pub fn kind_name(k: nibble_core::DeviceKind) -> &'static str {
    use nibble_core::DeviceKind;
    match k {
        DeviceKind::Phone => "phone",
        DeviceKind::Tablet => "tablet",
        DeviceKind::Desktop => "desktop",
        DeviceKind::Laptop => "laptop",
        DeviceKind::Unspecified => "unknown",
    }
}

/// A left-aligned text table with a header row.
pub fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: Vec<&str>| {
        let last = cells.len() - 1;
        for (i, c) in cells.iter().enumerate() {
            out.push_str(c);
            if i != last {
                let pad = widths[i] - c.chars().count() + 2;
                out.extend(std::iter::repeat_n(' ', pad));
            }
        }
        out.push('\n');
    };
    line(header.to_vec());
    for r in rows {
        line(r.iter().map(String::as_str).collect());
    }
    out
}

/// "5s ago", "3m ago", "2h ago", "4d ago".
pub fn age(now_unix: u64, then_unix: u64) -> String {
    let d = now_unix.saturating_sub(then_unix);
    match d {
        0..=59 => format!("{d}s ago"),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86_399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_control_and_bidi() {
        assert_eq!(clean("ab\x1b[31mc\n\u{202E}d\u{200B}e\t"), "ab[31mcde");
        assert_eq!(clean("Pixel \u{1F4F1}"), "Pixel \u{1F4F1}");
        assert_eq!(clean(&"x".repeat(200)).chars().count(), 64);
    }

    #[test]
    fn one_line_escapes_breaks() {
        assert_eq!(one_line("a\nb\r\nc"), "a\\nb\\r\\nc");
    }

    #[test]
    fn qr_has_quiet_zone_and_fits_a_link() {
        let link = format!("nibble://pair?v=1&{}", "a".repeat(400));
        let lines = qr_lines(&link).expect("fits");
        assert!(lines.len() > 20);
        // First and last rows are quiet zone: only spaces between the colour codes.
        let blank = |l: &str| {
            l.trim_start_matches("\x1b[30;47m")
                .trim_end_matches("\x1b[0m")
                .chars()
                .all(|c| c == ' ')
        };
        assert!(blank(&lines[0]));
        assert!(blank(lines.last().unwrap()));
        assert!(qr_lines(&"z".repeat(5000)).is_none());
    }

    #[test]
    fn table_aligns() {
        let t = table(&["A", "BB"], &[vec!["xxx".into(), "y".into()]]);
        assert_eq!(t, "A    BB\nxxx  y\n");
    }

    #[test]
    fn ages() {
        assert_eq!(age(100, 90), "10s ago");
        assert_eq!(age(1000, 100), "15m ago");
        assert_eq!(age(100, 200), "0s ago");
    }
}
