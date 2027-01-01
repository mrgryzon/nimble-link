// SPDX-License-Identifier: GPL-3.0-or-later
//! Prints the probe facts and the detected backend for the current session.
//! `cargo run -p nibble-clipboard --example probe`

#![allow(clippy::print_stdout)]

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let (probe, detection) = nibble_clipboard::detect_backend().await;
    println!("wayland: {:?}", probe.wayland);
    println!("portal:  {}", probe.portal);
    println!("x11:     {}", probe.x11);
    match detection {
        Some(d) => println!(
            "backend: {}{}",
            d.kind,
            if d.degraded { " (degraded)" } else { "" }
        ),
        None => println!("backend: none"),
    }
}
