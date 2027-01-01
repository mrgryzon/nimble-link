// SPDX-License-Identifier: GPL-3.0-or-later
//! Logging peer-supplied text (docs/protocol/07 §7.6): truncated to 64 bytes, every byte outside
//! printable ASCII (`0x20`–`0x7e`) escaped, so a peer cannot forge log lines.

use std::fmt;

/// Peer-supplied bytes are logged up to this many bytes.
pub const MAX_LOGGED_PEER_BYTES: usize = 64;

/// Display adapter: at most 64 bytes, non-printable bytes as `\xNN`, backslash as `\\`, and
/// `…` if truncated.
#[derive(Clone, Copy)]
pub struct Escaped<'a>(pub &'a [u8]);

impl fmt::Display for Escaped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (shown, cut) = if self.0.len() > MAX_LOGGED_PEER_BYTES {
            (&self.0[..MAX_LOGGED_PEER_BYTES], true)
        } else {
            (self.0, false)
        };
        for &b in shown {
            match b {
                b'\\' => f.write_str("\\\\")?,
                0x20..=0x7e => write!(f, "{}", b as char)?,
                _ => write!(f, "\\x{b:02x}")?,
            }
        }
        if cut {
            f.write_str("…")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Escaped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{self}\"")
    }
}

/// [`Escaped`] as a `String`.
pub fn escape(bytes: &[u8]) -> String {
    Escaped(bytes).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_and_truncates() {
        assert_eq!(escape(b"ok text"), "ok text");
        assert_eq!(escape(b"a\nb\x1b[31m"), "a\\x0ab\\x1b[31m");
        assert_eq!(escape("é\\".as_bytes()), "\\xc3\\xa9\\\\");
        let long = [b'x'; 100];
        let s = escape(&long);
        assert_eq!(s, format!("{}…", "x".repeat(64)));
    }
}
