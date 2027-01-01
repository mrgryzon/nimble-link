// SPDX-License-Identifier: GPL-3.0-or-later
//! The transfers that are not over, and their words. No widgets.

use std::collections::{BTreeMap, HashSet};

use crate::client::{FileState, Transfer};
use crate::text;

/// Names longer than this are cut before a label gets them; a narrow label cuts further.
const NAME: usize = 120;
/// In the message about failed files, which wraps.
const SHORT_NAME: usize = 48;
/// Failed files that the message names.
const LINES: usize = 8;

#[derive(Debug, Default)]
pub(crate) struct Transfers {
    /// By ID: the oldest first.
    open: BTreeMap<u64, Transfer>,
    /// IDs are not used again while a daemon runs: a late reply cannot bring one back.
    ended: HashSet<u64>,
}

impl Transfers {
    /// A `FilesChanged`. Returns the transfer if it is over now.
    pub(crate) fn update(&mut self, t: Transfer) -> Option<Transfer> {
        if t.state == FileState::Ended {
            self.open.remove(&t.id);
            return self.ended.insert(t.id).then_some(t);
        }
        if !self.ended.contains(&t.id) {
            self.open.insert(t.id, t);
        }
        None
    }

    /// The reply of `FileTransfers`. A signal that came first is newer.
    pub(crate) fn load(&mut self, list: Vec<Transfer>) {
        for t in list {
            if t.state != FileState::Ended && !self.ended.contains(&t.id) {
                self.open.entry(t.id).or_insert(t);
            }
        }
    }

    pub(crate) fn open(&self) -> impl Iterator<Item = &Transfer> {
        self.open.values()
    }
}

/// What a row of a transfer shows. The names are private: no `Debug`.
pub(crate) struct Line {
    pub(crate) id: u64,
    pub(crate) peer: String,
    pub(crate) incoming: bool,
    /// The first name, or the number of files while the names are unknown.
    pub(crate) name: String,
    /// "and 2 more", or empty.
    pub(crate) more: String,
    pub(crate) state: String,
    pub(crate) asking: bool,
    /// Size done of size in all; empty while the sizes are unknown.
    pub(crate) size: String,
    pub(crate) fraction: f64,
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{n} files")
    }
}

/// The row of `t`, which goes to or comes from the device `peer`.
pub(crate) fn line(t: &Transfer, peer: &str, connected: bool) -> Line {
    let first = t.names.first().map(|n| text::file_name(n, NAME));
    let (name, more) = match first.filter(|n| !n.is_empty()) {
        Some(name) if t.names.len() > 1 => (name, format!("and {} more", t.names.len() - 1)),
        Some(name) => (name, String::new()),
        None => (count(t.names.len()), String::new()),
    };
    // Between two files of one transfer the daemon says "waiting" for a moment.
    let started = t.done_bytes > 0 || t.done_files > 0;
    let moving = t.state == FileState::Running || (started && connected);
    let state = match (t.state, t.incoming) {
        (FileState::Asking, _) => {
            let what = if t.names.len() == 1 {
                "a file".into()
            } else {
                count(t.names.len())
            };
            format!("{peer} wants to send {what}. Waiting for your answer.")
        }
        (_, false) if moving => format!("Sending to {peer}"),
        (_, true) if moving => format!("Receiving from {peer}"),
        (_, false) if !connected => {
            format!("Waiting for {peer}. Files are sent when it is connected again.")
        }
        (_, true) if !connected => {
            format!("Waiting for {peer}. Files are received when it is connected again.")
        }
        (_, false) => format!("Waiting for an answer on {peer}"),
        (_, true) => format!("Waiting to receive from {peer}"),
    };
    let size = |n| gtk::glib::format_size(n).to_string();
    let size = match (t.state, t.total_bytes) {
        (_, 0) => String::new(),
        (FileState::Asking, total) => size(total),
        (_, total) => format!("{} of {}", size(t.done_bytes.min(total)), size(total)),
    };
    #[allow(clippy::cast_precision_loss)]
    let fraction = if t.total_bytes == 0 {
        0.0
    } else {
        (t.done_bytes as f64 / t.total_bytes as f64).min(1.0)
    };
    Line {
        id: t.id,
        peer: t.peer.clone(),
        incoming: t.incoming,
        name,
        more,
        state,
        asking: t.state == FileState::Asking,
        size,
        fraction,
    }
}

/// What to say about a transfer that is over.
pub(crate) struct Outcome {
    pub(crate) title: String,
    /// Why files failed; `None`: the title says it all.
    pub(crate) details: Option<String>,
    /// Where received files are, if some arrived.
    pub(crate) folder: Option<String>,
}

/// The daemon's reason as a sentence.
fn sentence(reason: &str) -> String {
    let reason = text::detail(reason);
    let mut chars = reason.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => "The files could not be sent.".into(),
    }
}

/// The daemon's words for what a user stopped here.
const CANCELLED: &str = "cancelled";

pub(crate) fn outcome(t: &Transfer, peer: &str) -> Outcome {
    let folder = t.folder.clone().filter(|_| t.incoming && t.saved > 0);
    let short = |title: String, folder| Outcome {
        title,
        details: None,
        folder,
    };
    if t.failed.is_empty() {
        let n = count(t.saved);
        let title = if t.incoming {
            format!("Received {n} from {peer}")
        } else {
            format!("Sent {n} to {peer}")
        };
        return short(title, folder);
    }
    // When one file cannot be read the others are "cancelled": that says nothing.
    let mut failed: Vec<&(u32, String)> = t.failed.iter().filter(|f| f.1 != CANCELLED).collect();
    if failed.is_empty() {
        let title = match t.saved {
            0 => "Transfer cancelled".into(),
            1 => "Cancelled. 1 file had arrived.".into(),
            n => format!("Cancelled. {n} files had arrived."),
        };
        return short(title, folder);
    }
    let title = match (t.incoming, t.saved) {
        (false, 0) => format!("Files were not sent to {peer}"),
        (false, _) => format!("Not all files were sent to {peer}"),
        (true, 0) => format!("No files from {peer} arrived"),
        (true, _) => format!("Not all files from {peer} arrived"),
    };
    let one_reason = failed.iter().all(|f| f.1 == failed[0].1);
    let named = failed
        .iter()
        .any(|f| t.names.get(f.0 as usize).is_some_and(|n| !n.is_empty()));
    // A refusal of the whole offer: one sentence, not the same for every file.
    let whole = t.saved == 0 && one_reason && failed.len() == t.names.len();
    let details = if whole && (failed.len() > 1 || !named) {
        sentence(&failed[0].1)
    } else {
        let mut details = String::new();
        if t.saved > 0 {
            details = format!("{} of {} arrived.\n\n", t.saved, count(t.names.len()));
        }
        let rest = failed.len().saturating_sub(LINES);
        failed.truncate(LINES);
        let lines: Vec<String> = failed
            .iter()
            .map(|(index, why)| {
                let name = t.names.get(*index as usize).filter(|n| !n.is_empty());
                let name = name.map_or_else(
                    || format!("File {}", u64::from(*index) + 1),
                    |n| text::file_name(n, SHORT_NAME),
                );
                format!("{name}: {}", text::detail(why))
            })
            .collect();
        // A line may wrap: a gap shows where the next file starts.
        details.push_str(&lines.join("\n\n"));
        if rest > 0 {
            details.push_str(&format!("\n\nand {rest} more"));
        }
        details
    };
    Outcome {
        title,
        details: Some(details),
        folder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transfer(names: &[&str]) -> Transfer {
        Transfer {
            id: 1,
            names: names.iter().map(|&n| n.to_owned()).collect(),
            total_bytes: 4_000_000,
            ..Transfer::default()
        }
    }

    #[test]
    fn rows_say_where_things_stand() {
        let mut t = transfer(&["a\u{202e}.pdf", "b", "c"]);
        let words = |t: &Transfer, connected| line(t, "Pixel", connected).state;
        assert_eq!(
            words(&t, false),
            "Waiting for Pixel. Files are sent when it is connected again."
        );
        assert_eq!(words(&t, true), "Waiting for an answer on Pixel");
        t.done_files = 1;
        assert_eq!(words(&t, true), "Sending to Pixel");
        t.state = FileState::Running;
        t.done_bytes = 1_000_000;
        let l = line(&t, "Pixel", true);
        assert_eq!((l.name.as_str(), l.more.as_str()), ("a.pdf", "and 2 more"));
        assert_eq!(l.size.replace('\u{a0}', " "), "1.0 MB of 4.0 MB");
        assert!((l.fraction - 0.25).abs() < 1e-9);
        t.incoming = true;
        assert_eq!(words(&t, true), "Receiving from Pixel");
        t.state = FileState::Asking;
        assert!(words(&t, true).starts_with("Pixel wants to send 3 files."));
        // Not looked at yet.
        let l = line(&transfer(&["", ""]), "Pixel", true);
        assert_eq!((l.name.as_str(), l.more.as_str()), ("2 files", ""));
    }

    #[test]
    fn an_end_is_told_once_and_stays() {
        let mut all = Transfers::default();
        let t = transfer(&["a"]);
        assert!(all.update(t.clone()).is_none());
        let mut over = t.clone();
        over.state = FileState::Ended;
        assert!(all.update(over.clone()).is_some());
        assert!(all.update(over).is_none());
        // A reply or signal from before.
        all.load(vec![t.clone()]);
        assert!(all.update(t.clone()).is_none());
        assert_eq!(all.open().count(), 0);
        // A reply does not put an older state over a newer one.
        let mut newer = t.clone();
        (newer.id, newer.done_bytes) = (2, 5);
        all.update(newer);
        let mut older = t;
        older.id = 2;
        all.load(vec![older]);
        assert_eq!(all.open().map(|t| t.done_bytes).collect::<Vec<_>>(), [5]);
    }

    #[test]
    fn outcomes() {
        let mut t = transfer(&["a.pdf", "b.pdf"]);
        t.state = FileState::Ended;
        t.saved = 2;
        t.folder = Some("/f".into());
        let o = outcome(&t, "Pixel");
        assert_eq!(o.title, "Sent 2 files to Pixel");
        assert!(o.details.is_none() && o.folder.is_none());
        t.incoming = true;
        let o = outcome(&t, "Pixel");
        assert_eq!(o.title, "Received 2 files from Pixel");
        assert_eq!(o.folder.as_deref(), Some("/f"));

        (t.incoming, t.saved) = (false, 0);
        let why = "the other device does not accept files from this device";
        t.failed = vec![(0, why.into()), (1, why.into())];
        let o = outcome(&t, "Pixel");
        assert_eq!(o.title, "Files were not sent to Pixel");
        assert_eq!(
            o.details.as_deref(),
            Some("The other device does not accept files from this device.")
        );

        t.saved = 1;
        t.failed = vec![(1, "the file cannot be read".into())];
        let o = outcome(&t, "Pixel");
        assert_eq!(
            o.details.as_deref(),
            Some("1 of 2 files arrived.\n\nb.pdf: the file cannot be read")
        );

        // The daemon has no name for a file it could not look at.
        let mut t = transfer(&["", ""]);
        t.failed = vec![
            (0, "cancelled".into()),
            (1, "the file cannot be read".into()),
        ];
        let o = outcome(&t, "Pixel");
        assert_eq!(
            o.details.as_deref(),
            Some("File 2: the file cannot be read")
        );
        t.failed = vec![(0, "cancelled".into()), (1, "cancelled".into())];
        assert_eq!(outcome(&t, "Pixel").title, "Transfer cancelled");

        let mut t = transfer(&["x"; 20]);
        t.saved = 1;
        t.failed = (0..19)
            .map(|i| (i, "the file cannot be read".into()))
            .collect();
        assert!(
            outcome(&t, "Pixel")
                .details
                .unwrap()
                .ends_with("\n\nand 11 more")
        );
    }
}
