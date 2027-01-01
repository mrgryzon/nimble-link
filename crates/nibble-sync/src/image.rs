// SPDX-License-Identifier: GPL-3.0-or-later
//! The image formats of `clip.image` (docs/protocol/05 §5.2, 08 §8.2). The bytes are never
//! decoded or converted: only the first few are compared with the format's signature.

/// Default largest image we send and receive.
pub const DEFAULT_MAX_IMAGE_BYTES: u64 = 20 << 20;
/// An advertised or configured image limit is clamped to this.
pub const MAX_IMAGE_BYTES_CEILING: u64 = 64 << 20;
/// Most image pulls running at once, over all peers (07 §7.1).
pub const MAX_IMAGE_PULLS: usize = 2;

/// An image format we carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// `image/png`
    Png,
    /// `image/jpeg`
    Jpeg,
    /// `image/webp`
    Webp,
    /// `image/gif`
    Gif,
}

impl ImageFormat {
    /// Every format, the preferred one of a copy first.
    pub const ALL: [ImageFormat; 4] = [Self::Png, Self::Jpeg, Self::Webp, Self::Gif];

    /// The canonical MIME type.
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }

    /// The format with exactly this canonical MIME type.
    pub fn from_mime(mime: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.mime() == mime)
    }

    /// True if `data` starts with the format's signature.
    pub fn matches(self, data: &[u8]) -> bool {
        match self {
            Self::Png => data.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Jpeg => data.starts_with(&[0xff, 0xd8, 0xff]),
            Self::Webp => data.starts_with(b"RIFF") && data.get(8..12) == Some(&b"WEBP"[..]),
            Self::Gif => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures() {
        let samples: [(ImageFormat, &[u8]); 5] = [
            (ImageFormat::Png, b"\x89PNG\r\n\x1a\n..."),
            (ImageFormat::Jpeg, b"\xff\xd8\xff\xe0..."),
            (ImageFormat::Webp, b"RIFF\x01\x02\x03\x04WEBPVP8 "),
            (ImageFormat::Gif, b"GIF87a..."),
            (ImageFormat::Gif, b"GIF89a..."),
        ];
        for (format, data) in samples {
            for other in ImageFormat::ALL {
                assert_eq!(other.matches(data), other == format, "{format:?} {other:?}");
            }
            assert!(!format.matches(&data[..2]));
            assert_eq!(ImageFormat::from_mime(format.mime()), Some(format));
        }
        assert_eq!(ImageFormat::from_mime("image/svg+xml"), None);
        assert_eq!(ImageFormat::from_mime("IMAGE/PNG"), None);
    }
}
