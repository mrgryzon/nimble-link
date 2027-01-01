// SPDX-License-Identifier: GPL-3.0-or-later
//! Attaches the Wayland data-control backend to `$WAYLAND_DISPLAY` and prints every event.
//! Never prints content: MIME lists, flags and lengths only.
//!
//! `cargo run -p nibble-clipboard --example watch -- [auto|ext|wlr] [read] [write <text>]`
//! With `read`, each foreign text change is read (cap 1 MiB) and its length printed. With
//! `write <text>`, the text is offered right after attaching (marker `example.1`).

#![allow(clippy::print_stdout, clippy::print_stderr)]

use nibble_clipboard::{
    ClipboardBackend, ClipboardEvent, ProtocolPreference, WaylandBackend, WriteOptions,
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1).peekable();
    let pref = match args.peek().map(String::as_str) {
        Some("ext") => ProtocolPreference::Ext,
        Some("wlr") => ProtocolPreference::Wlr,
        Some("auto") => ProtocolPreference::Auto,
        _ => ProtocolPreference::Auto,
    };
    if matches!(
        args.peek().map(String::as_str),
        Some("auto" | "ext" | "wlr")
    ) {
        args.next();
    }
    let mut read = false;
    let mut write = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "read" => read = true,
            "write" => write = args.next(),
            other => eprintln!("ignoring argument {other}"),
        }
    }
    let backend = match WaylandBackend::connect(pref).await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("connect failed: {e}");
            std::process::exit(1);
        }
    };
    println!("backend: {}", backend.kind());
    let mut events = backend.take_events().expect("first take");
    if let Some(text) = write {
        let len = text.len();
        let opts = WriteOptions {
            marker: Some("example.1".into()),
            sensitive: false,
        };
        match backend.write_text(text, opts).await {
            Ok(()) => println!("wrote {len} bytes"),
            Err(e) => println!("write failed: {e}"),
        }
    }
    while let Some(ev) = events.recv().await {
        match ev {
            ClipboardEvent::Selection(s) => {
                println!(
                    "selection initial={} own={} sensitive={} mimes=[{}]",
                    s.initial,
                    s.own_marker,
                    s.sensitive,
                    s.mimes.join(", ")
                );
                if read && s.is_foreign_text_change() {
                    match backend.read_text(1 << 20).await {
                        Ok(t) => println!("  read {} bytes", t.text.len()),
                        Err(e) => println!("  read failed: {e}"),
                    }
                }
            }
            ClipboardEvent::Cancelled => println!("cancelled (our source was replaced)"),
            ClipboardEvent::Failed(w) => println!("failed: {w}"),
            ClipboardEvent::Stopped | ClipboardEvent::Locked => break,
            ClipboardEvent::Lost(w) => {
                println!("lost: {w}");
                break;
            }
        }
    }
}
