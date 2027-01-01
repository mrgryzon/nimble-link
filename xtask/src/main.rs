// SPDX-License-Identifier: GPL-3.0-or-later
//! Repository automation, run as `cargo xtask <command>`.
//!
//! Commands:
//! - `spdx`: fail if a tracked source file lacks the GPL-3.0-or-later SPDX header.
//! - `proto [--check]`: generate the prost types of `proto/` into `nibble-proto` (or check them).
//! - `vectors [--check]`: regenerate `testvectors/*.json` from the crates (or check them).
//! - `bindings [--check]`: generate the Kotlin bindings of `nibble-ffi` (or check them).
//! - `notices [--android <modules>] <out>`: write the licences of the software inside our programs.
#![forbid(unsafe_code)]
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod bindings;
mod notices;
mod proto;
mod vectors;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Error type of the codegen commands: they only report and exit.
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  spdx                check SPDX headers
  proto [--check]     generate crates/nibble-proto/src/gen from proto/ (--check: fail on drift)
  vectors [--check]   regenerate testvectors/*.json (--check: fail on drift)
  bindings [--check]  generate the Kotlin bindings of nibble-ffi (--check: fail on drift)
  notices [--android <modules>] <out>
                      write the licences of the software inside the programs (or the Android app)";

const SPDX_TAG: &str = "SPDX-License-Identifier: GPL-3.0-or-later";
/// The header must appear within this many leading lines (room for a shebang).
const HEADER_LINES: usize = 5;
/// Extensions of files we write by hand and that must carry the header.
const CHECKED_EXTENSIONS: &[&str] = &["rs", "kt", "kts", "sh", "proto"];
/// Generated or third-party files that keep their own license header.
const EXEMPT: &[&str] = &["android/gradlew", "android/gradlew.bat"];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    if args.first().is_some_and(|c| c == "notices") {
        return exit(notices::run(&rest));
    }
    let check = match rest.as_slice() {
        [] => false,
        ["--check"] => true,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let result = match args.first().map(String::as_str) {
        Some("spdx") if !check => return spdx(),
        Some("proto") => proto::run(check),
        Some("vectors") => vectors::run(check),
        Some("bindings") => bindings::run(check),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    exit(result)
}

fn exit(result: Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn spdx() -> ExitCode {
    let root = repo_root();
    let out = match Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(&root)
        .output()
    {
        Ok(out) if out.status.success() => out,
        Ok(out) => {
            eprintln!(
                "git ls-files failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            return ExitCode::FAILURE;
        }
        Err(err) => {
            eprintln!("cannot run git: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut missing = Vec::new();
    let mut checked = 0usize;
    for rel in out.stdout.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        let rel = String::from_utf8_lossy(rel);
        if !needs_header(&rel) {
            continue;
        }
        let path = root.join(&*rel);
        // Deleted but still in the index.
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        checked += 1;
        if !has_header(&contents) {
            missing.push(rel.into_owned());
        }
    }

    if missing.is_empty() {
        println!("spdx: {checked} files ok");
        ExitCode::SUCCESS
    } else {
        eprintln!("spdx: missing `{SPDX_TAG}` in the first {HEADER_LINES} lines of:");
        for path in &missing {
            eprintln!("  {path}");
        }
        ExitCode::FAILURE
    }
}

fn repo_root() -> PathBuf {
    // xtask/Cargo.toml lives one level below the workspace root.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a parent directory")
        .to_path_buf()
}

fn needs_header(rel: &str) -> bool {
    if EXEMPT.contains(&rel) {
        return false;
    }
    if rel.starts_with(".githooks/") {
        return true;
    }
    Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| CHECKED_EXTENSIONS.contains(&e))
}

fn has_header(contents: &str) -> bool {
    contents
        .lines()
        .take(HEADER_LINES)
        .any(|l| l.contains(SPDX_TAG))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_detection() {
        assert!(has_header(
            "// SPDX-License-Identifier: GPL-3.0-or-later\nfn main() {}\n"
        ));
        assert!(has_header(
            "#!/usr/bin/env bash\n# SPDX-License-Identifier: GPL-3.0-or-later\n"
        ));
        assert!(!has_header("fn main() {}\n"));
        assert!(!has_header("// SPDX-License-Identifier: MIT\n"));
        assert!(!has_header(
            "1\n2\n3\n4\n5\n// SPDX-License-Identifier: GPL-3.0-or-later\n"
        ));
    }

    #[test]
    fn file_selection() {
        assert!(needs_header("crates/nibble-core/src/lib.rs"));
        assert!(needs_header("android/app/build.gradle.kts"));
        assert!(needs_header(".devcontainer/post-create.sh"));
        assert!(needs_header(".githooks/pre-commit"));
        assert!(!needs_header("android/gradlew"));
        assert!(!needs_header("Cargo.toml"));
        assert!(!needs_header("docs/protocol/00-overview.md"));
    }
}
