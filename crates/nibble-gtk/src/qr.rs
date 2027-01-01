// SPDX-License-Identifier: GPL-3.0-or-later
//! The pairing code as a picture: black on white with its quiet zone, in every theme.

use adw::prelude::*;
use gtk::{gdk, glib};
use qrcode::{Color, EcLevel, QrCode};

/// Modules of white around the code.
const QUIET: usize = 4;
/// The picture is at most this wide, unless modules would get smaller than 4 pixels.
const MAX_SIZE: usize = 280;
const MIN_MODULE: usize = 4;

/// The pixels of `text` as a QR code, one byte per pixel (0 or 255), and the edge length.
pub fn pixels(text: &str) -> Option<(Vec<u8>, usize)> {
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::L).ok()?;
    let width = code.width();
    let modules = width + 2 * QUIET;
    let module = (MAX_SIZE / modules).max(MIN_MODULE);
    let size = modules * module;
    let colors = code.to_colors();
    let mut pixels = vec![255; size * size];
    for (i, _) in colors
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == Color::Dark)
    {
        let (x, y) = (i % width + QUIET, i / width + QUIET);
        for row in y * module..(y + 1) * module {
            pixels[row * size + x * module..row * size + (x + 1) * module].fill(0);
        }
    }
    Some((pixels, size))
}

/// The same as a texture.
pub(crate) fn texture(text: &str) -> Option<gdk::Texture> {
    let (pixels, size) = pixels(text)?;
    let edge = i32::try_from(size).ok()?;
    let bytes = glib::Bytes::from_owned(pixels);
    Some(gdk::MemoryTexture::new(edge, edge, gdk::MemoryFormat::G8, &bytes, size).upcast())
}
