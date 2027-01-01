// SPDX-License-Identifier: GPL-3.0-or-later
//! What the pages that look into another device's shared folders show: the state of one folder,
//! the chosen files and the words. No widgets.
//!
//! Names are private and **untrusted**: they are shown through [`text::file_name`] only, and sent
//! back to the daemon as they came.

use std::collections::BTreeSet;

use crate::client::{Entry, Error, Listing, Refusal};
use crate::text;

/// The daemon's limit for one copy.
pub(crate) const MAX_COPY: usize = 128;
/// Names longer than this are cut before a label gets them; a narrow label cuts further.
const NAME: usize = 200;

/// Why a folder is not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Problem {
    /// The other device does not let this computer look.
    NotShared,
    NotAvailable,
    Busy,
    /// The connection is gone.
    Lost,
    /// "Sync" is off here.
    Paused,
    Invalid,
    Failed,
}

impl Problem {
    /// From the daemon's answer: the sentences are `BrowseError` of the core.
    pub(crate) fn from_refusal(r: &Refusal) -> Self {
        let why = r.why.as_deref().unwrap_or_default();
        match r.error {
            Error::Refused if why.contains("does not share") => Self::NotShared,
            Error::Refused if why.contains("not available") => Self::NotAvailable,
            Error::Refused if why.contains("busy") => Self::Busy,
            Error::Refused if why.contains("not reachable") => Self::Lost,
            Error::Refused if why.contains("not valid") => Self::Invalid,
            Error::Paused => Self::Paused,
            Error::UnknownPeer | Error::NotRunning | Error::Unreachable => Self::Lost,
            _ => Self::Failed,
        }
    }

    /// Title and explanation; `peer` is the device's name.
    pub(crate) fn words(self, peer: &str) -> (String, String) {
        let (title, what) = match self {
            Self::NotShared => (
                "Not shared with this computer".to_owned(),
                format!(
                    "{peer} does not let this computer look through its folders. It can be \
                     turned on there."
                ),
            ),
            Self::NotAvailable => (
                "Not available".to_owned(),
                "It was removed, is not shared any more or was refused: the other device does \
                 not say which."
                    .to_owned(),
            ),
            Self::Busy => (
                format!("{peer} is busy"),
                "Try again in a moment.".to_owned(),
            ),
            Self::Lost => (
                "Connection lost".to_owned(),
                format!("The folder is read again when {peer} is connected."),
            ),
            Self::Paused => (
                "Sync is off".to_owned(),
                "Turn on “Sync” on the main page.".to_owned(),
            ),
            Self::Invalid => (
                "That did not work".to_owned(),
                format!("{peer} sent an answer that is not valid."),
            ),
            Self::Failed => (
                "That did not work".to_owned(),
                "The folder could not be read.".to_owned(),
            ),
        };
        (title, what)
    }
}

#[derive(Debug, Default)]
pub(crate) enum State {
    #[default]
    Loading,
    Listed(Listing),
    Problem(Problem),
}

/// One folder that is being looked at.
#[derive(Debug, Default)]
pub(crate) struct Level {
    /// The request whose answer counts.
    asked: u64,
    pub(crate) state: State,
    /// Indices into the entries.
    chosen: BTreeSet<usize>,
}

impl Level {
    /// A new request: answers to older ones count no more.
    pub(crate) fn ask(&mut self) -> u64 {
        self.asked += 1;
        self.state = State::Loading;
        self.chosen.clear();
        self.asked
    }

    /// The answer to request `asked`. False: it is late, nothing changes.
    pub(crate) fn answer(&mut self, asked: u64, answer: Result<Listing, Problem>) -> bool {
        if asked != self.asked || !matches!(self.state, State::Loading) {
            return false;
        }
        self.state = match answer {
            Ok(listing) => State::Listed(listing),
            Err(problem) => State::Problem(problem),
        };
        true
    }

    /// Nothing can be read for now: what is shown goes, and what is on its way does not count.
    pub(crate) fn block(&mut self, problem: Problem) {
        self.asked += 1;
        self.chosen.clear();
        self.state = State::Problem(problem);
    }

    pub(crate) fn entry(&self, index: usize) -> Option<&Entry> {
        match &self.state {
            State::Listed(listing) => listing.entries.get(index),
            _ => None,
        }
    }

    pub(crate) fn is_chosen(&self, index: usize) -> bool {
        self.chosen.contains(&index)
    }

    /// Choose a file or leave it. `Err`: it would be one too many.
    pub(crate) fn toggle(&mut self, index: usize) -> Result<bool, String> {
        if self.entry(index).is_none_or(|e| e.folder) {
            return Ok(false);
        }
        if self.chosen.remove(&index) {
            return Ok(false);
        }
        if self.chosen.len() >= MAX_COPY {
            return Err(format!("Choose at most {MAX_COPY} files at once."));
        }
        self.chosen.insert(index);
        Ok(true)
    }

    pub(crate) fn chosen_count(&self) -> usize {
        self.chosen.len()
    }

    /// Names and sizes of the chosen files, as listed.
    pub(crate) fn chosen_files(&self) -> Vec<(String, u64)> {
        let files = self.chosen.iter().filter_map(|&i| self.entry(i));
        files.map(|e| (e.name.clone(), e.size)).collect()
    }

    pub(crate) fn clear_chosen(&mut self) {
        self.chosen.clear();
    }

    /// There is a file to choose.
    pub(crate) fn has_files(&self) -> bool {
        matches!(&self.state, State::Listed(l) if l.entries.iter().any(|e| !e.folder))
    }
}

/// A name as shown: one line, without what hides or turns text around.
pub(crate) fn shown_name(name: &str) -> String {
    let name = text::file_name(name, NAME);
    if name.trim().is_empty() {
        "Unnamed".into()
    } else {
        name
    }
}

/// When it was last changed, or nothing.
fn changed(entry: &Entry) -> Option<String> {
    let seconds = u64::try_from(entry.modified_ms / 1000).unwrap_or(0);
    (seconds > 0).then(|| text::date(seconds))
}

/// Size and date of a file; the date of a folder.
pub(crate) fn detail(entry: &Entry) -> String {
    let size = (!entry.folder).then(|| gtk::glib::format_size(entry.size).to_string());
    let parts: Vec<String> = size.into_iter().chain(changed(entry)).collect();
    parts.join(" · ")
}

/// What a screen reader says for a row. `chosen` counts for files only.
pub(crate) fn spoken(entry: &Entry, chosen: bool) -> String {
    let mut parts = vec![shown_name(&entry.name)];
    parts.push(if entry.folder { "folder" } else { "file" }.into());
    let detail = detail(entry);
    if !detail.is_empty() {
        parts.push(detail.replace(" · ", ", "));
    }
    if !entry.folder {
        parts.push(if chosen { "selected" } else { "not selected" }.into());
    }
    parts.join(", ")
}

/// What else the list has to say.
pub(crate) fn notes(listing: &Listing) -> Vec<String> {
    let mut notes = Vec::new();
    if listing.more {
        notes.push("There are more files than can be shown.".to_owned());
    }
    match listing.left_out {
        0 => {}
        1 => notes.push("1 item has a name that cannot be shown.".into()),
        n => notes.push(format!("{n} items have names that cannot be shown.")),
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, folder: bool) -> Entry {
        Entry {
            name: name.into(),
            folder,
            size: 2_000_000,
            ..Entry::default()
        }
    }

    fn listing(files: usize) -> Listing {
        let mut entries = vec![entry("sub", true)];
        entries.extend((0..files).map(|i| entry(&format!("f{i}"), false)));
        Listing {
            entries,
            ..Listing::default()
        }
    }

    #[test]
    fn a_late_answer_changes_nothing() {
        let mut level = Level::default();
        let first = level.ask();
        let second = level.ask();
        assert!(!level.answer(first, Ok(listing(1))));
        assert!(matches!(level.state, State::Loading));
        assert!(level.answer(second, Ok(listing(1))));
        assert!(!level.answer(second, Err(Problem::Busy)), "once");
        // Nor after the connection went.
        let third = level.ask();
        level.block(Problem::Lost);
        assert!(!level.answer(third, Ok(listing(1))));
        assert!(matches!(level.state, State::Problem(Problem::Lost)));
    }

    #[test]
    fn only_files_are_chosen_and_not_too_many() {
        let mut level = Level::default();
        assert_eq!(level.toggle(1), Ok(false), "nothing listed");
        let asked = level.ask();
        level.answer(asked, Ok(listing(200)));
        assert!(level.has_files());
        assert_eq!(level.toggle(0), Ok(false), "a folder");
        assert_eq!(level.toggle(1), Ok(true));
        assert_eq!(level.toggle(1), Ok(false));
        for i in 1..=MAX_COPY {
            assert_eq!(level.toggle(i), Ok(true));
        }
        assert!(level.toggle(MAX_COPY + 1).unwrap_err().contains("128"));
        assert_eq!(level.chosen_count(), MAX_COPY);
        assert_eq!(level.chosen_files()[0], ("f0".to_owned(), 2_000_000));
        level.ask();
        assert_eq!(level.chosen_count(), 0);
    }

    #[test]
    fn words() {
        let refused = |why: &str| {
            Problem::from_refusal(&Refusal {
                error: Error::Refused,
                why: Some(why.into()),
            })
        };
        // The sentences of `BrowseError` in the core.
        for (why, problem) in [
            (
                "the other device does not share folders with this device",
                Problem::NotShared,
            ),
            ("the folder is not available", Problem::NotAvailable),
            ("the other device is busy", Problem::Busy),
            ("the other device is not reachable", Problem::Lost),
            (
                "the other device sent an answer that is not valid",
                Problem::Invalid,
            ),
            ("newer", Problem::Failed),
        ] {
            assert_eq!(refused(why), problem, "{why}");
        }
        let gone = Refusal {
            error: Error::Unreachable,
            why: None,
        };
        assert_eq!(Problem::from_refusal(&gone), Problem::Lost);

        let mut e = entry("a\u{202e}fdp.exe\nb", false);
        assert_eq!(shown_name(&e.name), "afdp.exeb");
        assert_eq!(shown_name("\u{200b}"), "Unnamed");
        assert_eq!(detail(&e).replace('\u{a0}', " "), "2.0 MB");
        e.modified_ms = 1_800_000_000_000;
        assert!(detail(&e).ends_with("2027"), "{}", detail(&e));
        let said = spoken(&e, true).replace('\u{a0}', " ");
        assert!(said.starts_with("afdp.exeb, file, 2.0 MB, "), "{said}");
        assert!(said.ends_with("2027, selected"), "{said}");
        assert_eq!(spoken(&entry("x", true), true), "x, folder");

        let mut l = listing(0);
        assert!(notes(&l).is_empty());
        (l.more, l.left_out) = (true, 2);
        assert_eq!(
            notes(&l),
            [
                "There are more files than can be shown.",
                "2 items have names that cannot be shown."
            ]
        );
    }
}
