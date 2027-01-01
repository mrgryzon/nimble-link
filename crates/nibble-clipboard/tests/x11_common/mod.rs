// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared helpers for tests that need a private X server: starts `Xvfb` on a free display and
//! drives `xclip`. Reusable by other crates' tests: copy this module.
#![allow(dead_code, clippy::print_stderr)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};

/// A private Xvfb that is killed on drop.
pub struct Xvfb {
    child: Child,
    /// `":N"`, usable as `DISPLAY` and for `X11Backend::connect(Some(..))`.
    pub display: String,
}

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

impl Xvfb {
    /// Starts Xvfb, or returns `None` (and says why on stderr) if `Xvfb` or `xclip` is missing,
    /// so tests skip cleanly on machines without them.
    pub fn start() -> Option<Self> {
        if !have("Xvfb") || Command::new("xclip").arg("-version").output().is_err() {
            // CI sets NIBBLE_REQUIRE_COMPOSITORS=...,xvfb so that a skip is a failure.
            assert!(
                !std::env::var("NIBBLE_REQUIRE_COMPOSITORS")
                    .is_ok_and(|v| v.split(',').any(|x| x.trim().eq_ignore_ascii_case("xvfb"))),
                "xvfb is required (NIBBLE_REQUIRE_COMPOSITORS) but Xvfb or xclip is missing"
            );
            eprintln!("skipping: Xvfb and xclip are required");
            return None;
        }
        // `-displayfd 1` makes Xvfb pick a free display and print its number on stdout.
        let mut child = Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "640x480x24",
                "-nolisten",
                "tcp",
                "-noreset",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut line = String::new();
        BufReader::new(child.stdout.take()?)
            .read_line(&mut line)
            .ok()?;
        let n: u32 = line.trim().parse().ok()?;
        Some(Self {
            child,
            display: format!(":{n}"),
        })
    }

    /// Kills the server (simulates a crash or logout).
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// `xclip` taking CLIPBOARD (or `selection`) with `data` offered as `target`. The child
    /// serves until it loses the selection or is dropped.
    pub fn xclip_copy(&self, selection: &str, target: &str, data: &[u8]) -> Xclip {
        let mut child = Command::new("xclip")
            .args(["-quiet", "-selection", selection, "-t", target, "-i"])
            .env("DISPLAY", &self.display)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn xclip");
        let mut stdin = child.stdin.take().expect("xclip stdin");
        let data = data.to_vec();
        // A thread: a large payload would fill the pipe before xclip reads it all.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
        Xclip(child)
    }

    /// `xclip -o`: the CLIPBOARD as `target`, or `None` if xclip fails (no owner, refused).
    pub fn xclip_paste(&self, target: &str) -> Option<Vec<u8>> {
        let out = Command::new("xclip")
            .args(["-selection", "clipboard", "-o", "-t", target])
            .env("DISPLAY", &self.display)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A running `xclip` source, killed on drop.
pub struct Xclip(Child);

impl Drop for Xclip {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
