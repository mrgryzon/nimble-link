// SPDX-License-Identifier: GPL-3.0-or-later
//! Attaches the GNOME portal backend (RemoteDesktop + Clipboard) and prints every event.
//! Never prints content or the restore token: MIME lists, flags and lengths only.
//!
//! `cargo run -p nibble-clipboard --example watch_portal -- [--token-file PATH] [read] [write <text>]`
//! The restore token is kept in `--token-file` (default `./portal-restore-token`, mode 0600;
//! example only, the daemon uses its `SecretStore`). The first run shows GNOME's consent dialog.
//! With `read`, each foreign text change is read (cap 1 MiB) and its length printed. With
//! `write <text>`, the text is offered right after attaching (marker `example.1`).

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use nibble_clipboard::{
    ClipboardBackend, ClipboardEvent, PortalBackend, RestoreTokenStore, WriteOptions,
};

struct FileStore(PathBuf);

impl RestoreTokenStore for FileStore {
    fn load(&self) -> Option<String> {
        let s = std::fs::read_to_string(&self.0).ok()?;
        Some(s.trim().to_owned()).filter(|s| !s.is_empty())
    }
    fn store(&self, token: &str) {
        use std::io::Write;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.0);
        if let Err(e) = f.and_then(|mut f| f.write_all(token.as_bytes())) {
            eprintln!("could not store the restore token: {e}");
        }
    }
    fn clear(&self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mut token_file = PathBuf::from("portal-restore-token");
    let mut read = false;
    let mut write = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--token-file" => token_file = args.next().unwrap_or_default().into(),
            "read" => read = true,
            "write" => write = args.next(),
            other => eprintln!("ignoring argument {other}"),
        }
    }
    let hook = Arc::new(|e| println!("consent: {e:?}"));
    let backend = match PortalBackend::connect(Arc::new(FileStore(token_file)), hook).await {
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
