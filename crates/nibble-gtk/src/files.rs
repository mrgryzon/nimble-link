// SPDX-License-Identifier: GPL-3.0-or-later
//! Which of the chosen or dropped files the daemon can be asked to send. No widgets.

use std::path::{Path, PathBuf};

use gtk::gio;
use gtk::gio::prelude::*;

use crate::text;

/// The daemon's limit for one transfer.
const MAX_FILES: usize = 128;

/// The path of a file on this computer, if the bus can carry it (it takes text only).
pub(crate) fn local_path(file: &gio::File) -> Option<String> {
    file.path()?.into_os_string().into_string().ok()
}

/// Where a file dialog for `folder` starts: there, or in the nearest folder above it that exists.
/// The folder for received files is made when the first one arrives, and the dialog shows an error
/// for one that is not there.
pub(crate) fn nearest_folder(folder: &str) -> Option<PathBuf> {
    let mut up = Path::new(folder).ancestors();
    up.find(|p| p.is_dir()).map(Path::to_path_buf)
}

/// The paths to send, or the sentence that says why nothing is sent.
pub(crate) fn paths(files: &[gio::File]) -> Result<Vec<String>, String> {
    if files.is_empty() {
        return Err("There is no file to send.".into());
    }
    if files.len() > MAX_FILES {
        return Err(format!("Choose at most {MAX_FILES} files at once."));
    }
    files
        .iter()
        .map(|file| {
            let path = local_path(file)
                .ok_or("Only files on this computer with a readable name can be sent.")?;
            // Looked at here, where the name is still known. The daemon looks again.
            let meta = std::fs::metadata(&path);
            if meta.as_ref().is_ok_and(std::fs::Metadata::is_dir) {
                return Err("Folders cannot be sent. Choose files.".to_owned());
            }
            if meta.is_ok_and(|m| m.is_file()) && std::fs::File::open(&path).is_ok() {
                return Ok(path);
            }
            let name = file.basename().unwrap_or_default();
            let name = text::file_name(&name.to_string_lossy(), 40);
            Err(format!("{name} cannot be read."))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialog_starts_in_a_folder_that_exists() {
        let here = env!("CARGO_MANIFEST_DIR");
        let start = |below: &str| nearest_folder(&format!("{here}/{below}")).unwrap();
        assert_eq!(start("src"), Path::new(here).join("src"));
        assert_eq!(start("gone/Nibble Link"), Path::new(here));
        assert_eq!(start("Cargo.toml"), Path::new(here));
        assert_eq!(nearest_folder(""), None);
    }

    #[test]
    fn only_readable_local_files() {
        // The crate's own folder stands for a folder, its manifest for a file.
        let here = env!("CARGO_MANIFEST_DIR");
        let file = |name: &str| gio::File::for_path(format!("{here}/{name}"));
        let ok = paths(&[file("Cargo.toml")]).unwrap();
        assert_eq!(ok, [format!("{here}/Cargo.toml")]);
        let why = |files: &[gio::File]| paths(files).unwrap_err();
        assert!(why(&[file("Cargo.toml"), file("src")]).starts_with("Folders"));
        assert_eq!(why(&[file("gone.pdf")]), "gone.pdf cannot be read.");
        let remote = gio::File::for_uri("sftp://192.0.2.1/a");
        assert!(why(&[remote]).starts_with("Only files on this computer"));
        assert!(why(&[]).contains("no file"));
        let many = vec![file("Cargo.toml"); MAX_FILES + 1];
        assert!(why(&many).contains("128"));
    }
}
