// SPDX-License-Identifier: GPL-3.0-or-later
//! The page instead of the devices while there is nothing to show: connecting, daemon not
//! running, stopped or failed.

use std::cell::Cell;

use adw::prelude::*;

use crate::picture::Picture;
use crate::state::View;
use crate::text;

const COMMAND: &str = "systemctl --user start nibbled.service";

#[derive(Debug)]
pub(crate) struct Unavailable {
    pub(crate) page: adw::StatusPage,
    pub(crate) start: gtk::Button,
    spinner: adw::Spinner,
    /// Text that is not markup: the daemon's detail, or why "Start" failed.
    pub(crate) note: gtk::Label,
    command: gtk::Label,
    shows: Cell<Option<Picture>>,
}

impl Unavailable {
    pub(crate) fn new() -> Self {
        let spinner = adw::Spinner::builder()
            .width_request(32)
            .height_request(32)
            .build();
        let label = || {
            gtk::Label::builder()
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .justify(gtk::Justification::Center)
                .build()
        };
        let note = label();
        let command = label();
        command.set_label(COMMAND);
        command.set_selectable(true);
        command.add_css_class("monospace");
        let start = gtk::Button::builder()
            .label("Start")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let child = gtk::Box::new(gtk::Orientation::Vertical, 12);
        child.append(&spinner);
        child.append(&start);
        child.append(&note);
        child.append(&command);
        let page = adw::StatusPage::builder().child(&child).build();
        Self {
            page,
            start,
            spinner,
            note,
            command,
            shows: Cell::default(),
        }
    }

    /// Show `view` ([`View::Running`] has no page here).
    pub(crate) fn show(&self, view: &View) {
        let (picture, title, description) = match view {
            View::Connecting => (Picture::Waiting, "Connecting…", ""),
            View::Starting => (Picture::Waiting, "Starting…", ""),
            View::NoBus => (
                Picture::Attention,
                "Cannot reach the session bus",
                "Nibble Link needs a desktop session with D-Bus.",
            ),
            View::NotRunning => (
                Picture::Off,
                "Sync is not running",
                "The background service “nibbled” is not running.",
            ),
            View::Activating => (
                Picture::Waiting,
                "Starting…",
                "If your desktop asks you to unlock the keyring, do so.",
            ),
            View::NoIdentity => (
                Picture::Attention,
                "Keyring not available",
                "The keyring holding this device’s identity is locked or missing. Unlock it, \
                 then press “Start”.",
            ),
            View::Stopped => (
                Picture::Off,
                "Sync stopped",
                "The background service is stopping.",
            ),
            View::Failed(_) => (
                Picture::Attention,
                "Sync failed",
                "The background service cannot sync.",
            ),
            View::Running => return,
        };
        if self.shows.replace(Some(picture)) != Some(picture) {
            self.page.set_paintable(picture.paintable().as_ref());
        }
        self.page.set_title(title);
        self.page
            .set_description(Some(description).filter(|d| !d.is_empty()));
        // Only these pass by themselves.
        self.spinner.set_visible(picture == Picture::Waiting);
        self.start
            .set_visible(matches!(view, View::NotRunning | View::NoIdentity));
        let detail = match view {
            View::Failed(d) => text::detail(d),
            _ => String::new(),
        };
        self.note.set_visible(!detail.is_empty());
        self.note.set_label(&detail);
        self.command.set_visible(false);
    }

    pub(crate) fn picture(&self) -> Option<Picture> {
        self.shows.get()
    }

    /// "Start" did not work: say so and name the command.
    pub(crate) fn start_failed(&self) {
        self.note
            .set_label("Could not start it from here. Run this in a terminal:");
        self.note.set_visible(true);
        self.command.set_visible(true);
    }
}
