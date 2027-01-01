// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask notices [--android <modules>] <out>`: one text file with the licences of the
//! software of others that is inside our programs, made while the packages are built.
//!
//! Without `--android` it covers `nibbled` and `nibble-gtk` for this computer. With it, the
//! library of the Android app and the Gradle modules listed in `<modules>`
//! (`group:name:version`, one per line).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::{Result, repo_root};

const DESKTOP: &[&str] = &["nibble-daemon", "nibble-gtk"];
const ANDROID: &[&str] = &["nibble-ffi"];
const ANDROID_TARGETS: &[&str] = &["aarch64-linux-android", "x86_64-linux-android"];

const APACHE: &str = include_str!("../licenses/Apache-2.0.txt");
const MIT: &str = include_str!("../licenses/MIT.txt");
const MPL: &str = include_str!("../licenses/MPL-2.0.txt");
/// Inside JNA's native library.
const LIBFFI: &str = include_str!("../licenses/libffi.txt");
/// Inside CameraX's native library.
const LIBYUV: &str = include_str!("../licenses/libyuv.txt");

/// Maven groups under Apache-2.0, as their POMs say (JNA offers it beside the LGPL).
/// `androidx.*` and `org.jetbrains*` are too. Anything else has to be looked at first.
const APACHE_GROUPS: &[&str] = &[
    "com.google.auto.value",
    "com.google.code.findbugs",
    "com.google.dagger",
    "com.google.errorprone",
    "com.google.guava",
    "com.google.zxing",
    "jakarta.inject",
    "javax.inject",
    "net.java.dev.jna",
    "org.jspecify",
];

/// A piece of software and the licence texts that have to go with it.
#[derive(Debug)]
struct Component {
    name: String,
    licence: String,
    texts: Vec<String>,
}

pub fn run(args: &[&str]) -> Result<()> {
    let (modules, out) = match args {
        [out] => (None, out),
        ["--android", modules, out] => (Some(modules), out),
        _ => return Err("usage: cargo xtask notices [--android <modules>] <out>".into()),
    };
    let root = repo_root();
    let mut components = match modules {
        None => crates(&root, DESKTOP, &[&host()?])?,
        Some(_) => crates(&root, ANDROID, ANDROID_TARGETS)?,
    };
    components.push(Component {
        name: "Rust standard library".into(),
        licence: "MIT OR Apache-2.0, Copyright The Rust Project contributors".into(),
        texts: vec![MIT.into(), APACHE.into()],
    });
    if let Some(modules) = modules {
        components.extend(gradle(&std::fs::read_to_string(modules)?)?);
    }
    let out = Path::new(out);
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(out, render(&components))?;
    println!(
        "notices: {} components -> {}",
        components.len(),
        out.display()
    );
    Ok(())
}

fn output(program: &std::ffi::OsStr, args: &[&str], dir: &Path) -> Result<String> {
    let out = Command::new(program).args(args).current_dir(dir).output()?;
    if !out.status.success() {
        return Err(format!(
            "{} {} failed: {}",
            program.display(),
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

fn cargo(args: &[&str], dir: &Path) -> Result<String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    output(&cargo, args, dir)
}

fn host() -> Result<String> {
    let version = output("rustc".as_ref(), &["-vV"], &repo_root())?;
    let host = version.lines().find_map(|l| l.strip_prefix("host: "));
    Ok(host.ok_or("rustc -vV names no host")?.to_owned())
}

/// The crates of others that are linked into `packages` of the workspace in `dir`.
///
/// `cargo tree` says which: it uses the features of these packages only, and can leave out
/// dev dependencies, build tools and proc macros, which only run while building.
fn crates(dir: &Path, packages: &[&str], targets: &[&str]) -> Result<Vec<Component>> {
    let mut found = BTreeMap::new();
    for target in targets {
        let mut args = vec!["tree", "--locked", "--target", target];
        args.extend(["--edges", "normal,no-proc-macro", "--prefix", "none"]);
        args.extend(["--format", "{p}"]);
        for package in packages {
            args.extend(["--package", package]);
        }
        let tree = cargo(&args, dir)?;
        // "name v1.2.3", then maybe a path or "(*)".
        let linked: BTreeSet<(&str, &str)> = tree
            .lines()
            .filter_map(|line| {
                let mut words = line.split(' ');
                Some((words.next()?, words.next()?.strip_prefix('v')?))
            })
            .collect();

        let metadata = [
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            target,
        ];
        let metadata: Value = serde_json::from_str(&cargo(&metadata, dir)?)?;
        let own: BTreeSet<&str> = metadata["workspace_members"]
            .as_array()
            .ok_or("cargo metadata: no workspace members")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for package in metadata["packages"]
            .as_array()
            .ok_or("cargo metadata: no packages")?
        {
            let text = |key: &str| package[key].as_str().unwrap_or_default();
            let (name, version) = (text("name"), text("version"));
            if own.contains(text("id")) || !linked.contains(&(name, version)) {
                continue;
            }
            let key = (name.to_owned(), version.to_owned());
            if found.contains_key(&key) {
                continue;
            }
            let crate_dir = Path::new(text("manifest_path"))
                .parent()
                .ok_or("cargo metadata: no manifest path")?;
            let authors: Vec<&str> = package["authors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let component = component(
                &format!("{name} {version}"),
                text("license"),
                &authors,
                crate_dir,
                package["license_file"].as_str(),
            )?;
            found.insert(key, component);
        }
    }
    Ok(found.into_values().collect())
}

/// What one crate asks for: the licence files of its source, else the standard text.
fn component(
    name: &str,
    licence: &str,
    authors: &[&str],
    dir: &Path,
    licence_file: Option<&str>,
) -> Result<Component> {
    let mut files = Vec::new();
    licence_files(dir, &mut files)?;
    if let Some(file) = licence_file.map(|f| dir.join(f))
        && !files.contains(&file)
    {
        files.push(file);
    }
    files.sort();

    let mut texts = Vec::new();
    // Copyright blocks of protocol descriptions that are compiled in (Wayland).
    let mut blocks = Vec::new();
    for file in files {
        let text = String::from_utf8_lossy(&std::fs::read(&file)?).into_owned();
        if file.extension().is_some_and(|e| e == "xml") {
            blocks.extend(copyright_blocks(&text));
        } else {
            texts.push(text);
        }
    }

    let mut licence_line = licence.to_owned();
    if texts.is_empty() {
        // "A OR B" (or the old "A/B"): one of them is enough.
        let standard = licence
            .split(" OR ")
            .flat_map(|l| l.split('/'))
            .find_map(|l| match l.trim() {
                "Apache-2.0" => Some(APACHE),
                "MIT" => Some(MIT),
                "MPL-2.0" => Some(MPL),
                _ => None,
            })
            .ok_or_else(|| {
                format!(
                    "{name}: no licence file in {} and no standard text for {licence:?} \
                     in xtask/licenses/",
                    dir.display()
                )
            })?;
        texts.push(standard.to_owned());
        if !authors.is_empty() {
            let _ = write!(licence_line, ", by {}", authors.join(", "));
        }
    }
    texts.extend(blocks);

    Ok(Component {
        name: name.to_owned(),
        licence: licence_line,
        texts,
    })
}

/// Licence files, also those of bundled sources, and the XML files that carry a copyright.
fn licence_files(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_uppercase();
        if entry.file_type()?.is_dir() {
            // Not part of what gets linked.
            if !name.starts_with('.')
                && !matches!(&*name, "TARGET" | "TESTS" | "EXAMPLES" | "BENCHES")
            {
                licence_files(&path, found)?;
            }
        } else if is_licence_file(&name) || name.ends_with(".XML") {
            found.push(path);
        }
    }
    Ok(())
}

/// `name` in upper case.
fn is_licence_file(name: &str) -> bool {
    let named = [
        "LICENSE",
        "LICENCE",
        "COPYING",
        "NOTICE",
        "COPYRIGHT",
        "UNLICENSE",
        "PATENTS",
    ]
    .iter()
    .any(|start| name.starts_with(start));
    // "license.rs" and the like are code.
    let code = [
        ".RS", ".YML", ".YAML", ".TOML", ".JSON", ".PY", ".C", ".H", ".SH",
    ]
    .iter()
    .any(|end| name.ends_with(end));
    named && !code
}

fn copyright_blocks(xml: &str) -> Vec<String> {
    xml.split("<copyright>")
        .skip(1)
        .filter_map(|rest| rest.split_once("</copyright>"))
        .map(|(block, _)| {
            let lines: Vec<&str> = block.trim().lines().map(str::trim).collect();
            lines.join("\n")
        })
        .collect()
}

/// The Gradle libraries of the app and what is inside them.
fn gradle(modules: &str) -> Result<Vec<Component>> {
    let mut found = Vec::new();
    for module in modules.lines().filter(|l| !l.is_empty()) {
        let mut parts = module.split(':');
        let (Some(group), Some(name), Some(version)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("not a module: {module:?}").into());
        };
        // Only a list of versions: nothing of it is in the app.
        if name.ends_with("-bom") {
            continue;
        }
        let (licence, text) = if group.starts_with("androidx.")
            || group.starts_with("org.jetbrains")
            || APACHE_GROUPS.contains(&group)
        {
            ("Apache-2.0", APACHE)
        } else if group == "org.checkerframework" {
            (
                "MIT, Copyright 2004-present by the Checker Framework developers",
                MIT,
            )
        } else {
            return Err(format!(
                "{module}: unknown licence; look at its POM and add it to xtask/src/notices.rs"
            )
            .into());
        };
        // What the NOTICE file in its jar says; Apache-2.0 asks to pass that on.
        let notice = if group == "jakarta.inject" {
            ", by the Eclipse Jakarta Dependency Injection project; \
             Jakarta Dependency Injection is a trademark of the Eclipse Foundation"
        } else {
            ""
        };
        found.push(Component {
            name: format!("{group}:{name} {version}"),
            licence: format!("{licence}{notice}"),
            texts: vec![text.to_owned()],
        });
        let inside = match (group, name) {
            ("net.java.dev.jna", "jna") => Some(("libffi (in JNA)", "MIT", LIBFFI)),
            ("androidx.camera", "camera-core") => {
                Some(("libyuv (in CameraX)", "BSD-3-Clause", LIBYUV))
            }
            _ => None,
        };
        if let Some((name, licence, text)) = inside {
            found.push(Component {
                name: name.to_owned(),
                licence: licence.to_owned(),
                texts: vec![text.to_owned()],
            });
        }
    }
    Ok(found)
}

/// The list of components, then every text once with the names of those it belongs to.
fn render(components: &[Component]) -> String {
    let mut out = String::from(
        "Licences of other software\n\n\
         Nibble Link is free software under the GNU GPL, version 3 or later. Its programs\n\
         contain the software listed here, under the licences and copyrights that follow.\n\
         The source of each Rust crate is at https://crates.io/crates/<name>/<version>.\n\n",
    );
    // Texts that differ in line breaks only are equal.
    let mut texts: Vec<(String, &str, Vec<&str>)> = Vec::new();
    let mut index = BTreeMap::new();
    for component in components {
        let _ = writeln!(out, "{}: {}", component.name, component.licence);
        for text in &component.texts {
            let words: Vec<&str> = text.split_whitespace().collect();
            let key = words.join(" ");
            let at = *index.entry(key.clone()).or_insert_with(|| {
                texts.push((key, text, Vec::new()));
                texts.len() - 1
            });
            let names = &mut texts[at].2;
            if names.last() != Some(&component.name.as_str()) {
                names.push(&component.name);
            }
        }
    }
    for (_, text, names) in texts {
        let _ = write!(
            out,
            "\n{}\nFor: {}\n\n{}\n",
            "=".repeat(78),
            names.join(", "),
            text.trim_matches(['\n', '\r'])
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, contents: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn crate_without_a_file_gets_the_standard_text_or_fails() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "src/license.rs", "code");
        let found = component("a 1.0.0", "MPL-2.0", &["Someone"], dir.path(), None).unwrap();
        assert_eq!(found.licence, "MPL-2.0, by Someone");
        assert_eq!(found.texts, [MPL]);

        let err = component("b 1.0.0", "Zlib", &[], dir.path(), None).unwrap_err();
        assert!(err.to_string().contains("b 1.0.0"), "{err}");
    }

    #[test]
    fn files_of_bundled_sources_and_protocol_copyrights_are_taken() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "LICENSE-MIT", "own");
        write(dir.path(), "vendor/c/COPYING", "bundled");
        write(dir.path(), "tests/LICENSE", "only tested with");
        write(
            dir.path(),
            "protocols/a.xml",
            "<protocol><copyright>\n   Someone\n</copyright></protocol>",
        );
        let found = component("a 1.0.0", "MIT", &[], dir.path(), None).unwrap();
        assert_eq!(found.texts, ["own", "bundled", "Someone"]);
    }

    #[test]
    fn equal_texts_appear_once() {
        let component = |name: &str, text: &str| Component {
            name: name.into(),
            licence: "MIT".into(),
            texts: vec![text.into()],
        };
        let out = render(&[
            component("a", "the  text\n"),
            component("b", "the text"),
            component("c", "another"),
        ]);
        assert_eq!(out.matches("the  text").count(), 1);
        assert!(!out.contains("\nthe text"));
        assert!(out.contains("For: a, b\n"), "{out}");
        assert!(out.contains("For: c\n"), "{out}");
    }

    #[test]
    fn dev_dependencies_and_proc_macros_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\"]\nexclude = [\"used\", \"tested\", \"derive\"]\n",
        );
        write(
            root,
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"1.0.0\"\n\
             [dependencies]\nused = { path = \"../used\" }\nderive = { path = \"../derive\" }\n\
             [dev-dependencies]\ntested = { path = \"../tested\" }\n",
        );
        write(root, "app/src/lib.rs", "");
        for name in ["used", "tested", "derive"] {
            let lib = if name == "derive" {
                "[lib]\nproc-macro = true\n"
            } else {
                ""
            };
            write(
                root,
                &format!("{name}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nlicense = \"MIT\"\n{lib}"
                ),
            );
            write(root, &format!("{name}/src/lib.rs"), "");
        }
        cargo(&["generate-lockfile", "--offline"], root).unwrap();

        let found = crates(root, &["app"], &[&host().unwrap()]).unwrap();
        let names: Vec<&str> = found.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["used 1.0.0"]);
    }

    #[test]
    fn gradle_modules() {
        let found = gradle(
            "androidx.camera:camera-core:1.0\nandroidx.compose:compose-bom:1\n\
             org.checkerframework:checker-qual:3\n",
        )
        .unwrap();
        let names: Vec<&str> = found.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "androidx.camera:camera-core 1.0",
                "libyuv (in CameraX)",
                "org.checkerframework:checker-qual 3"
            ]
        );
        assert!(gradle("com.google.android.gms:play-services:1\n").is_err());
    }
}
